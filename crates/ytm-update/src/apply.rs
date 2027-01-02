//! Putting a staged update in place so that it can never loop or leave a half install.
//!
//! * An [`Attempt`] record is written **before** anything is replaced (and, on Windows,
//!   before the helper is started). While a record for a version exists, that version is
//!   never applied automatically again.
//! * [`swap_files`] copies every new file next to its destination first, then keeps a
//!   backup of each old file and a journal while renaming the new ones into place. Any
//!   failure restores the backups; a journal left behind by a power cut is rolled back by
//!   [`recover`].
//! * The next start calls [`reconcile`]: a newer running version confirms the update and
//!   removes the leftovers; the old version running again blocks it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::version::Version;

/// The app's executable name inside a release.
pub const PAYLOAD_EXE: &str = "vyro.exe";
const ATTEMPT_FILE: &str = "attempt.json";
const JOURNAL_FILE: &str = "apply-journal.json";
const APP_LOCK: &str = "app.lock";
const HELPER_LOCK: &str = "helper.lock";
const READY_FILE: &str = "helper.ready";
const NEW: &str = "vyro-new";
const OLD: &str = "vyro-old";
const ASIDE: &str = "vyro-moved";

/// Where an apply attempt got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttemptStatus {
    /// Recorded; the files may be being replaced.
    Applying,
    /// The files were replaced; the new version has not started yet.
    Installed,
    /// It did not work. This version is not applied automatically again.
    Failed,
}

/// The durable record of the last attempt to apply an update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// The version being installed.
    pub version: String,
    /// The version that started the attempt.
    pub from: String,
    /// Seconds since the Unix epoch.
    pub at: u64,
    /// The result so far.
    pub status: AttemptStatus,
    /// The step that failed, for the log.
    #[serde(default)]
    pub step: String,
}

impl Attempt {
    /// A new record for an attempt that is about to start.
    pub fn new(version: &str, from: &str) -> Self {
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        Self {
            version: version.to_owned(),
            from: from.to_owned(),
            at,
            status: AttemptStatus::Applying,
            step: String::new(),
        }
    }
}

/// Writes a file so that a power cut leaves either the old or the new content.
fn write_durably(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("tmp");
    let mut file = File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path)
}

/// The last attempt, if one is recorded. An unreadable record counts as none.
pub fn read_attempt(staging: &Path) -> Option<Attempt> {
    serde_json::from_slice(&fs::read(staging.join(ATTEMPT_FILE)).ok()?).ok()
}

/// Records an attempt. Nothing may be applied unless this succeeded.
pub fn write_attempt(staging: &Path, attempt: &Attempt) -> io::Result<()> {
    write_durably(&staging.join(ATTEMPT_FILE), &serde_json::to_vec_pretty(attempt)?)
}

/// Forgets the last attempt ("Try again").
pub fn clear_attempt(staging: &Path) {
    let _ = fs::remove_file(staging.join(ATTEMPT_FILE));
}

/// The folder inside a staged archive that holds the app: the archive root, or the one
/// folder that wraps everything (releases up to 0.8.2 used `Vyro/`).
pub fn payload_root(staged: &Path) -> Option<PathBuf> {
    if staged.join(PAYLOAD_EXE).is_file() {
        return Some(staged.to_owned());
    }
    let mut found = fs::read_dir(staged)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join(PAYLOAD_EXE).is_file());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// A point in [`swap_files`] where a test can make things go wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Copying the new file next to its destination.
    Copy(usize),
    /// Writing the journal.
    Journal,
    /// Backing up the old file.
    Backup(usize),
    /// Renaming the new file into place.
    Replace(usize),
    /// Marking the journal as complete.
    Commit,
}

/// What an injected fault does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The step reports an error; the caller rolls back.
    Error,
    /// The process dies here: nothing is cleaned up.
    PowerCut,
}

/// Fault injection; the app always passes [`no_fault`].
pub type Faults<'a> = &'a dyn Fn(Step) -> Option<Fault>;

/// No injected faults.
pub fn no_fault(_: Step) -> Option<Fault> {
    None
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    install: PathBuf,
    committed: bool,
    /// Relative destination and whether a file was there before.
    files: Vec<(PathBuf, bool)>,
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{suffix}"))
}

/// Renames `from` over `to`. A running executable or loaded DLL cannot be overwritten on
/// Windows but can be renamed, so it is moved aside first in that case.
fn move_over(from: &Path, to: &Path) -> io::Result<()> {
    let Err(error) = fs::rename(from, to) else { return Ok(()) };
    if !to.is_file() {
        return Err(error);
    }
    let aside = sibling(to, ASIDE);
    let _ = fs::remove_file(&aside);
    fs::rename(to, &aside)?;
    if let Err(error) = fs::rename(from, to) {
        let _ = fs::rename(&aside, to);
        return Err(error);
    }
    let _ = fs::remove_file(&aside);
    Ok(())
}

fn copy_durably(from: &Path, to: &Path) -> io::Result<u64> {
    let temp = sibling(to, "vyro-part");
    let bytes = fs::copy(from, &temp)?;
    OpenOptions::new().write(true).open(&temp)?.sync_all()?;
    move_over(&temp, to)?;
    Ok(bytes)
}

fn list_files(root: &Path, relative: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            list_files(root, &path, out)?;
        } else if kind.is_file() {
            out.push(path);
        } else {
            return Err(io::Error::other("the staged update holds something that is not a file"));
        }
    }
    Ok(())
}

/// Replaces the files in `install` with those in `payload`, all or nothing.
///
/// `exe_name` is what the installed executable is called (it receives [`PAYLOAD_EXE`]);
/// it is replaced last, so an interrupted run still has the old program to recover with.
/// The journal and backups stay until [`finish`] or [`recover`]. Returns files and bytes.
pub fn swap_files(
    staging: &Path,
    payload: &Path,
    install: &Path,
    exe_name: &str,
    faults: Faults<'_>,
) -> io::Result<(usize, u64)> {
    let mut sources = Vec::new();
    list_files(payload, Path::new(""), &mut sources)?;
    if sources.is_empty() {
        return Err(io::Error::other("the staged update is empty"));
    }
    sources.sort_by_key(|path| (path == Path::new(PAYLOAD_EXE), path.clone()));
    let plan: Vec<(PathBuf, PathBuf)> = sources
        .into_iter()
        .map(|source| {
            let target = if source == Path::new(PAYLOAD_EXE) {
                PathBuf::from(exe_name)
            } else {
                source.clone()
            };
            (source, target)
        })
        .collect();

    // An earlier committed run's backups must never be mistaken for this one's.
    recover_uncommitted(staging);
    finish(staging);

    let mut journal = Journal { install: install.to_owned(), committed: false, files: Vec::new() };
    let mut bytes = 0u64;
    let prepared = (|| -> io::Result<()> {
        for (index, (source, target)) in plan.iter().enumerate() {
            let destination = install.join(target);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            inject(faults, Step::Copy(index))?;
            let _ = fs::remove_file(sibling(&destination, OLD));
            let new = sibling(&destination, NEW);
            bytes += fs::copy(payload.join(source), &new)?;
            OpenOptions::new().write(true).open(&new)?.sync_all()?;
            journal.files.push((target.clone(), destination.is_file()));
        }
        inject(faults, Step::Journal)?;
        save_journal(staging, &journal)
    })();
    if let Err(error) = prepared {
        if !is_power_cut(&error) {
            for (_, target) in &plan {
                let _ = fs::remove_file(sibling(&install.join(target), NEW));
            }
        }
        return Err(error);
    }

    let swapped = (|| -> io::Result<()> {
        for (index, (target, existed)) in journal.files.iter().enumerate() {
            let destination = install.join(target);
            inject(faults, Step::Backup(index))?;
            if *existed {
                copy_durably(&destination, &sibling(&destination, OLD))?;
            }
            inject(faults, Step::Replace(index))?;
            move_over(&sibling(&destination, NEW), &destination)?;
        }
        inject(faults, Step::Commit)?;
        journal.committed = true;
        save_journal(staging, &journal)
    })();
    if let Err(error) = swapped {
        if !is_power_cut(&error) {
            recover(staging);
        }
        return Err(error);
    }
    Ok((journal.files.len(), bytes))
}

#[derive(Debug)]
struct PowerCut;

impl std::fmt::Display for PowerCut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("power cut")
    }
}

impl std::error::Error for PowerCut {}

fn inject(faults: Faults<'_>, step: Step) -> io::Result<()> {
    match faults(step) {
        None => Ok(()),
        Some(Fault::Error) => Err(io::Error::other(format!("failed at {step:?}"))),
        Some(Fault::PowerCut) => Err(io::Error::other(PowerCut)),
    }
}

fn is_power_cut(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<PowerCut>())
}

fn save_journal(staging: &Path, journal: &Journal) -> io::Result<()> {
    write_durably(&staging.join(JOURNAL_FILE), &serde_json::to_vec(journal)?)
}

fn load_journal(staging: &Path) -> Option<Journal> {
    serde_json::from_slice(&fs::read(staging.join(JOURNAL_FILE)).ok()?).ok()
}

/// Puts the old files back. Returns false if some file could not be restored (the journal
/// is then kept for another try).
pub fn recover(staging: &Path) -> bool {
    let Some(journal) = load_journal(staging) else { return true };
    let mut complete = true;
    for (target, existed) in journal.files.iter().rev() {
        let destination = journal.install.join(target);
        let old = sibling(&destination, OLD);
        let _ = fs::remove_file(sibling(&destination, NEW));
        if old.is_file() {
            complete &= move_over(&old, &destination).is_ok();
        } else if !existed {
            let _ = fs::remove_file(&destination);
        }
    }
    if complete {
        let _ = fs::remove_file(staging.join(JOURNAL_FILE));
    }
    complete
}

fn recover_uncommitted(staging: &Path) {
    if load_journal(staging).is_some_and(|journal| !journal.committed) {
        recover(staging);
    }
}

/// Keeps the new files: removes the backups and the journal.
pub fn finish(staging: &Path) {
    let Some(journal) = load_journal(staging) else { return };
    for (target, _) in &journal.files {
        let destination = journal.install.join(target);
        for suffix in [OLD, NEW, ASIDE] {
            let _ = fs::remove_file(sibling(&destination, suffix));
        }
    }
    let _ = fs::remove_file(staging.join(JOURNAL_FILE));
}

/// What a start found out about the last attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Startup {
    /// Nothing was attempted.
    Clean,
    /// This start is the updated version.
    Updated(String),
    /// The update to this version did not work; do not retry it on your own.
    Blocked(String),
}

fn newer(version: &str, than: &str) -> bool {
    matches!(
        (Version::parse(version), Version::parse(than)),
        (Ok(a), Ok(b)) if a.is_newer_than(&b)
    )
}

/// Settles the last attempt at app start, before anything else could apply an update.
pub fn reconcile(staging: &Path, current_version: &str) -> Startup {
    let Some(attempt) = read_attempt(staging) else {
        recover_uncommitted(staging);
        remove_stale_stages(staging, current_version);
        return Startup::Clean;
    };
    if !newer(&attempt.version, current_version) {
        finish(staging);
        clear_attempt(staging);
        remove_stale_stages(staging, current_version);
        return Startup::Updated(current_version.to_owned());
    }
    // The old version is running again: whatever is half done goes back.
    recover(staging);
    if attempt.status != AttemptStatus::Failed {
        // Only the first time: a newer release may be staged by a later start.
        let _ = fs::remove_file(staging.join("pending.json"));
        let step = if attempt.step.is_empty() { "the old version started again" } else { "" };
        let failed = Attempt {
            status: AttemptStatus::Failed,
            step: format!("{}{step}", attempt.step),
            ..attempt.clone()
        };
        let _ = write_attempt(staging, &failed);
    }
    Startup::Blocked(attempt.version)
}

/// Removes staged folders and partial downloads of versions that are no longer newer.
fn remove_stale_stages(staging: &Path, current_version: &str) {
    let Ok(entries) = fs::read_dir(staging) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(version) = name.strip_prefix("ytm-update-") {
            if !newer(version, current_version) {
                let _ = fs::remove_dir_all(entry.path());
                let _ = fs::remove_file(staging.join("pending.json"));
            }
        } else if let Some(version) =
            name.strip_prefix("download-").and_then(|rest| rest.strip_suffix(".part"))
            && !newer(version, current_version)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Removes the copy that the 0.8.1 and 0.8.2 updaters wrote into `<install>/VYRO`.
/// Only files that also exist in the install folder itself are touched.
pub fn remove_nested_copy(install: &Path) {
    let nested = install.join("VYRO");
    if !install.join(PAYLOAD_EXE).is_file()
        || !nested.join(PAYLOAD_EXE).is_file()
        || !nested.join("BUILD-INFO.txt").is_file()
    {
        return;
    }
    let mut files = Vec::new();
    if list_files(&nested, Path::new(""), &mut files).is_err() {
        return;
    }
    for file in files {
        if install.join(&file).is_file() {
            let _ = fs::remove_file(nested.join(&file));
        }
    }
    for folder in ["assets/controls", "assets", ""] {
        let _ = fs::remove_dir(nested.join(folder));
    }
}

/// A file lock held for as long as the value lives.
#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] File);

fn try_lock(path: &Path) -> Option<Lock> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
    file.try_lock().ok()?;
    Some(Lock(file))
}

fn lock_within(path: &Path, wait: Duration) -> Option<Lock> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(lock) = try_lock(path) {
            return Some(lock);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Held by the running app; the helper waits until it is free.
pub fn app_lock(staging: &Path) -> Option<Lock> {
    lock_within(&staging.join(APP_LOCK), Duration::from_secs(2))
}

/// At app start: waits for a helper that is still working. True if there was one, in
/// which case the program on disk may have changed and the app should start it afresh.
pub fn wait_for_helper(staging: &Path, wait: Duration) -> bool {
    let path = staging.join(HELPER_LOCK);
    if !path.exists() || try_lock(&path).is_some() {
        return false;
    }
    let _ = lock_within(&path, wait);
    true
}

/// Waits for a just-started helper to report that it is running.
pub fn wait_for_ready(staging: &Path, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while !staging.join(READY_FILE).exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

/// Removes an earlier helper's ready mark, before starting a new one.
pub fn clear_ready(staging: &Path) {
    let _ = fs::remove_file(staging.join(READY_FILE));
}

/// What the helper process was asked to do.
#[derive(Debug, Clone)]
pub struct HelperJob {
    /// The updater's staging folder.
    pub staging: PathBuf,
    /// The folder holding the app.
    pub install: PathBuf,
    /// The installed executable's file name.
    pub exe_name: String,
    /// Start the app afterwards.
    pub restart: bool,
    /// How long to wait for the app to exit.
    pub wait_for_app: Duration,
    /// How long to keep retrying a locked file.
    pub retry_for: Duration,
    /// How long to watch the new version for its confirmation.
    pub watch_for: Duration,
}

impl HelperJob {
    /// The normal timings.
    pub fn new(staging: PathBuf, install: PathBuf, exe_name: String, restart: bool) -> Self {
        Self {
            staging,
            install,
            exe_name,
            restart,
            wait_for_app: Duration::from_secs(30),
            retry_for: Duration::from_secs(20),
            watch_for: Duration::from_secs(60),
        }
    }
}

/// The helper's connection to the outside: its log and starting the app.
pub trait HelperHost {
    /// One log line; holds versions, steps and error texts only.
    fn log(&self, line: &str);
    /// Starts the installed app.
    fn launch(&self, exe: &Path) -> io::Result<Child>;
    /// Fault injection for tests.
    fn fault(&self, _: Step) -> Option<Fault> {
        None
    }
}

/// How the helper ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperOutcome {
    /// The new files are in place.
    Installed,
    /// The old version is still (or again) installed.
    Failed,
    /// There was no attempt to carry out.
    NothingToDo,
}

/// The whole job of the helper process. `verified` returns the staged version and the
/// folder it was extracted to, after checking it again.
pub fn run_helper(
    job: &HelperJob,
    host: &dyn HelperHost,
    verified: impl FnOnce() -> Option<(String, PathBuf)>,
) -> HelperOutcome {
    let staging = &job.staging;
    let Some(helper_lock) = lock_within(&staging.join(HELPER_LOCK), Duration::from_secs(2)) else {
        host.log("another update helper is running");
        return HelperOutcome::NothingToDo;
    };
    let _ = fs::write(staging.join(READY_FILE), b"ready");
    host.log("update helper started; waiting for the app to close");
    let app = lock_within(&staging.join(APP_LOCK), job.wait_for_app);
    if app.is_none() {
        host.log("the app is still running; replacing its files anyway");
    }
    let exe = job.install.join(&job.exe_name);
    let (outcome, attempt) = match read_attempt(staging) {
        Some(attempt) if attempt.status == AttemptStatus::Applying => {
            let outcome = install_attempt(job, host, &attempt, verified);
            (outcome, Some(attempt))
        }
        _ => {
            host.log("no update attempt is recorded; nothing changed");
            (HelperOutcome::NothingToDo, None)
        }
    };
    // Released before starting the app, which waits for both.
    drop(app);
    drop(helper_lock);
    let _ = fs::remove_file(staging.join(READY_FILE));
    if !job.restart {
        return outcome;
    }
    match host.launch(&exe) {
        Ok(mut child) => {
            let Some(attempt) = attempt.filter(|_| outcome == HelperOutcome::Installed) else {
                return outcome;
            };
            let deadline = Instant::now() + job.watch_for;
            while Instant::now() < deadline && read_attempt(staging).is_some() {
                if let Ok(Some(status)) = child.try_wait() {
                    if !status.success() && read_attempt(staging).is_some() {
                        host.log("the new version stopped before it finished starting");
                        return roll_back(job, host, &attempt, "first start");
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            outcome
        }
        Err(error) => {
            host.log(&format!("could not start the app: {error}"));
            match attempt.filter(|_| outcome == HelperOutcome::Installed) {
                Some(attempt) => roll_back(job, host, &attempt, "start"),
                None => outcome,
            }
        }
    }
}

fn install_attempt(
    job: &HelperJob,
    host: &dyn HelperHost,
    attempt: &Attempt,
    verified: impl FnOnce() -> Option<(String, PathBuf)>,
) -> HelperOutcome {
    let fail = |step: &str| {
        host.log(&format!("update to {} failed: {step}", attempt.version));
        let failed =
            Attempt { status: AttemptStatus::Failed, step: step.to_owned(), ..attempt.clone() };
        let _ = write_attempt(&job.staging, &failed);
        let _ = fs::remove_file(job.staging.join("pending.json"));
        HelperOutcome::Failed
    };
    let Some((version, directory)) = verified() else { return fail("verify") };
    if version != attempt.version {
        return fail("verify: another version is staged");
    }
    let Some(payload) = payload_root(&directory) else { return fail("find the app in the update") };
    host.log(&format!("replacing files with version {version}"));
    let deadline = Instant::now() + job.retry_for;
    loop {
        let faults = |step| host.fault(step);
        match swap_files(&job.staging, &payload, &job.install, &job.exe_name, &faults) {
            Ok((files, bytes)) => {
                host.log(&format!("replaced {files} files ({bytes} bytes)"));
                break;
            }
            // A simulated power cut: the process is gone, so nothing more happens.
            Err(error) if is_power_cut(&error) => return HelperOutcome::Failed,
            Err(error) if Instant::now() < deadline => {
                host.log(&format!("replacing failed, trying again: {error}"));
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(error) => return fail(&format!("replace files: {error}")),
        }
    }
    let installed = Attempt { status: AttemptStatus::Installed, ..attempt.clone() };
    if write_attempt(&job.staging, &installed).is_err() {
        host.log("could not record the install");
    }
    let _ = fs::remove_file(job.staging.join("pending.json"));
    HelperOutcome::Installed
}

fn roll_back(
    job: &HelperJob,
    host: &dyn HelperHost,
    attempt: &Attempt,
    step: &str,
) -> HelperOutcome {
    let restored = recover(&job.staging);
    host.log(if restored {
        "the previous version is back"
    } else {
        "could not restore every file"
    });
    let failed =
        Attempt { status: AttemptStatus::Failed, step: step.to_owned(), ..attempt.clone() };
    let _ = write_attempt(&job.staging, &failed);
    if let Err(error) = host.launch(&job.install.join(&job.exe_name)) {
        host.log(&format!("could not start the app: {error}"));
    }
    HelperOutcome::Failed
}
