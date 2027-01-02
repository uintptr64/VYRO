//! Applying an update: nothing that goes wrong may leave a half install, a closed app or
//! a loop.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use ytm_update::apply::*;

const OLD: &str = "0.8.2";
const NEW: &str = "0.9.0";
const FILES: [&str; 4] = ["WebView2Loader.dll", "BUILD-INFO.txt", "assets/tray.ico", "vyro.exe"];
/// Where Setup puts the app, and an extracted portable zip. Both with spaces.
const LAYOUTS: [&str; 2] =
    ["User Name/AppData/Local/Programs/VYRO", "My Downloads/VYRO 0.8 portable/VYRO-windows"];

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("apply {name} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, version: &str) {
    for file in FILES {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{file} {version}")).unwrap();
    }
}

/// `Some(version)` when every file is of that one version.
fn installed(root: &Path) -> Option<&'static str> {
    [OLD, NEW].into_iter().find(|version| {
        FILES.iter().all(|file| {
            std::fs::read_to_string(root.join(file)).is_ok_and(|t| t == format!("{file} {version}"))
        })
    })
}

/// What the program in the folder would report as its version.
fn exe_version(root: &Path) -> &'static str {
    let text = std::fs::read_to_string(root.join("vyro.exe")).expect("the app is still there");
    if text.ends_with(NEW) { NEW } else { OLD }
}

struct Setup {
    _dir: Dir,
    staging: PathBuf,
    install: PathBuf,
    staged: PathBuf,
}

/// An old install, a staged new version (wrapped in `Vyro/` or not) and a record.
fn setup(name: &str, layout: &str, wrapped: bool) -> Setup {
    let dir = Dir::new(name);
    let staging = dir.0.join("cache dir/updates");
    let install = dir.0.join(layout);
    write(&install, OLD);
    let staged = staging.join(format!("ytm-update-{NEW}"));
    write(&if wrapped { staged.join("VYRO") } else { staged.clone() }, NEW);
    std::fs::write(staging.join("pending.json"), "{}").unwrap();
    write_attempt(&staging, &Attempt::new(NEW, OLD)).unwrap();
    Setup { _dir: dir, staging, install, staged }
}

#[derive(Default)]
struct Host {
    fault: Cell<Option<(Step, Fault)>>,
    log: RefCell<Vec<String>>,
    launches: Cell<u32>,
    /// What each started app does: the shell command it runs.
    script: Option<&'static str>,
    refuse_launch: bool,
}

impl HelperHost for Host {
    fn log(&self, line: &str) {
        self.log.borrow_mut().push(line.to_owned());
    }

    fn launch(&self, exe: &Path) -> std::io::Result<Child> {
        assert!(exe.is_file(), "never started without a program there");
        let earlier = self.launches.replace(self.launches.get() + 1);
        if self.refuse_launch && earlier == 0 {
            return Err(std::io::Error::other("refused"));
        }
        Command::new("sh").args(["-c", self.script.unwrap_or("exit 0")]).spawn()
    }

    fn fault(&self, step: Step) -> Option<Fault> {
        self.fault.get().and_then(|(at, fault)| (at == step).then_some(fault))
    }
}

fn job(s: &Setup, restart: bool) -> HelperJob {
    HelperJob {
        wait_for_app: Duration::from_millis(100),
        retry_for: Duration::ZERO,
        watch_for: Duration::from_secs(2),
        ..HelperJob::new(s.staging.clone(), s.install.clone(), "vyro.exe".into(), restart)
    }
}

fn run(s: &Setup, host: &Host, restart: bool) -> HelperOutcome {
    run_helper(&job(s, restart), host, || Some((NEW.to_owned(), s.staged.clone())))
}

/// Starts the app over and over: how often would it apply the update again?
fn further_attempts(s: &Setup) -> u32 {
    (0..5)
        .filter(|_| {
            let current = exe_version(&s.install);
            let state = reconcile(&s.staging, current);
            // The app applies only a newer version that is not blocked.
            current == OLD && !matches!(state, Startup::Blocked(_))
        })
        .count() as u32
}

#[test]
fn both_layouts_update_with_and_without_the_wrapping_folder() {
    for (index, layout) in LAYOUTS.into_iter().enumerate() {
        for wrapped in [true, false] {
            let s = setup(&format!("layout {index} {wrapped}"), layout, wrapped);
            let host = Host::default();
            assert_eq!(run(&s, &host, true), HelperOutcome::Installed);
            assert_eq!(installed(&s.install), Some(NEW));
            assert!(!s.install.join("VYRO").exists(), "nothing nested");
            assert_eq!(host.launches.get(), 1);
            assert_eq!(reconcile(&s.staging, NEW), Startup::Updated(NEW.into()));
            assert!(read_attempt(&s.staging).is_none());
            assert_eq!(std::fs::read_dir(&s.install).unwrap().count(), 4, "no backups left");
        }
    }
}

/// The copy the 0.8.1 and 0.8.2 updaters make: the staged tree as it is.
fn old_updater(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            old_updater(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn the_old_updater_works_only_with_a_flat_archive() {
    let wrapped = setup("old wrapped", LAYOUTS[0], true);
    old_updater(&wrapped.staged, &wrapped.install);
    assert_eq!(exe_version(&wrapped.install), OLD, "the reported loop");
    assert!(wrapped.install.join("VYRO/vyro.exe").is_file());

    let flat = setup("old flat", LAYOUTS[0], false);
    old_updater(&flat.staged, &flat.install);
    assert_eq!(installed(&flat.install), Some(NEW));

    // The copy the loop left behind goes away; the user's own files stay.
    std::fs::write(wrapped.install.join("VYRO/my notes.txt"), "mine").unwrap();
    remove_nested_copy(&wrapped.install);
    assert!(!wrapped.install.join("VYRO/vyro.exe").exists());
    assert!(wrapped.install.join("VYRO/my notes.txt").is_file());
    assert_eq!(installed(&wrapped.install), Some(OLD));
}

#[test]
fn a_failure_or_power_cut_at_any_step_never_half_installs_or_loops() {
    let mut steps = vec![Step::Journal, Step::Commit];
    for index in 0..FILES.len() {
        steps.extend([Step::Copy(index), Step::Backup(index), Step::Replace(index)]);
    }
    for (number, step) in steps.into_iter().enumerate() {
        for fault in [Fault::Error, Fault::PowerCut] {
            for (which, layout) in LAYOUTS.into_iter().enumerate() {
                let s = setup(&format!("step {number} {fault:?} {which}"), layout, true);
                let host = Host::default();
                host.fault.set(Some((step, fault)));
                assert_eq!(run(&s, &host, false), HelperOutcome::Failed, "{step:?} {fault:?}");
                assert_eq!(further_attempts(&s), 0, "{step:?} {fault:?}");
                // After the next start the folder holds one whole version.
                assert!(installed(&s.install).is_some(), "{step:?} {fault:?}");
                if fault == Fault::Error {
                    assert_eq!(installed(&s.install), Some(OLD), "{step:?}");
                }
            }
        }
    }
}

#[test]
fn a_failed_replace_still_restarts_the_old_app_when_asked() {
    let s = setup("restart after failure", LAYOUTS[0], false);
    let host = Host::default();
    host.fault.set(Some((Step::Replace(2), Fault::Error)));
    assert_eq!(run(&s, &host, true), HelperOutcome::Failed);
    assert_eq!((installed(&s.install), host.launches.get()), (Some(OLD), 1));
    assert_eq!(read_attempt(&s.staging).unwrap().status, AttemptStatus::Failed);
    assert!(host.log.borrow().iter().any(|line| line.contains("failed: replace files")));
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_replaced_rolls_back() {
    use std::os::unix::fs::PermissionsExt;
    let s = setup("locked", LAYOUTS[0], false);
    let assets = s.install.join("assets");
    std::fs::set_permissions(&assets, std::fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = run(&s, &Host::default(), false);
    std::fs::set_permissions(&assets, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(outcome, HelperOutcome::Failed);
    assert_eq!(installed(&s.install), Some(OLD));
    assert_eq!(further_attempts(&s), 0);
}

#[test]
fn a_bad_stage_changes_nothing() {
    for verified in [None, Some(("0.9.1".to_owned(), PathBuf::new()))] {
        let s = setup("bad stage", LAYOUTS[0], false);
        let outcome = run_helper(&job(&s, false), &Host::default(), || verified.clone());
        assert_eq!(outcome, HelperOutcome::Failed);
        assert_eq!(installed(&s.install), Some(OLD));
        assert_eq!(further_attempts(&s), 0);
    }
}

#[test]
fn a_helper_that_never_runs_is_not_tried_again() {
    let s = setup("never runs", LAYOUTS[0], false);
    assert_eq!(reconcile(&s.staging, OLD), Startup::Blocked(NEW.into()));
    assert_eq!(further_attempts(&s), 0);
    // A late helper finds the record closed and leaves the app alone.
    assert_eq!(run(&s, &Host::default(), false), HelperOutcome::NothingToDo);
    assert_eq!(installed(&s.install), Some(OLD));
    // "Try again" forgets it.
    clear_attempt(&s.staging);
    assert_eq!(reconcile(&s.staging, OLD), Startup::Clean);
}

#[test]
fn a_blocked_version_does_not_discard_a_newer_download() {
    let s = setup("newer stays", LAYOUTS[0], false);
    assert_eq!(reconcile(&s.staging, OLD), Startup::Blocked(NEW.into()));
    // A later release is staged, and the app is started again before it is applied.
    std::fs::write(s.staging.join("pending.json"), "newer").unwrap();
    assert_eq!(reconcile(&s.staging, OLD), Startup::Blocked(NEW.into()));
    assert!(s.staging.join("pending.json").exists());
}

#[test]
fn the_helper_waits_for_a_slow_exit() {
    let s = setup("slow exit", LAYOUTS[0], false);
    let app = app_lock(&s.staging).unwrap();
    let install = s.install.clone();
    let slow = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(installed(&install), Some(OLD), "nothing replaced while it ran");
        drop(app);
    });
    let mut job = job(&s, false);
    job.wait_for_app = Duration::from_secs(5);
    let outcome = run_helper(&job, &Host::default(), || Some((NEW.into(), s.staged.clone())));
    slow.join().unwrap();
    assert_eq!((outcome, installed(&s.install)), (HelperOutcome::Installed, Some(NEW)));
}

#[cfg(unix)]
#[test]
fn a_new_version_that_dies_at_first_start_is_rolled_back() {
    let s = setup("dies", LAYOUTS[0], false);
    let host = Host { script: Some("exit 3"), ..Host::default() };
    assert_eq!(run(&s, &host, true), HelperOutcome::Failed);
    assert_eq!(installed(&s.install), Some(OLD));
    assert_eq!(host.launches.get(), 2, "the old version is started again");
    assert_eq!(further_attempts(&s), 0);
}

#[test]
fn a_new_version_that_cannot_be_started_is_rolled_back() {
    let s = setup("refused", LAYOUTS[0], false);
    let host = Host { refuse_launch: true, ..Host::default() };
    assert_eq!(run(&s, &host, true), HelperOutcome::Failed);
    assert_eq!(installed(&s.install), Some(OLD));
    assert_eq!(host.launches.get(), 2);
}

#[test]
fn a_renamed_program_is_the_one_replaced() {
    let s = setup("renamed", LAYOUTS[1], false);
    std::fs::rename(s.install.join("vyro.exe"), s.install.join("music player.exe")).unwrap();
    let mut job = job(&s, false);
    job.exe_name = "music player.exe".into();
    let outcome = run_helper(&job, &Host::default(), || Some((NEW.into(), s.staged.clone())));
    assert_eq!(outcome, HelperOutcome::Installed);
    let text = std::fs::read_to_string(s.install.join("music player.exe")).unwrap();
    assert!(text.ends_with(NEW));
    assert!(!s.install.join("vyro.exe").exists());
}
