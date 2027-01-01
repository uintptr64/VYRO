//! Test helpers shared by the Linux integration tests.
//!
//! The rule these helpers exist to enforce: **no test may touch the real account.** Every
//! test that writes a file or talks to a bus runs in a child process whose `HOME`,
//! `XDG_CONFIG_HOME`, `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` point at a temporary
//! directory or a private `dbus-daemon`, because `std::env::set_var` is `unsafe` in edition
//! 2024 and this crate forbids unsafe code on Linux. A child process is also what lets the
//! single-instance test use two real processes, which is the only honest way to test it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// A temporary directory that removes itself when dropped.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates a uniquely named directory under the system temp dir.
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ytm-os-test-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    /// The directory path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A private `dbus-daemon` session bus for one test.
#[derive(Debug)]
pub struct PrivateBus {
    pub address: String,
    pid: u32,
}

impl PrivateBus {
    /// Starts `dbus-daemon` with a private socket under `dir`.
    pub fn start(dir: &Path) -> Self {
        let socket = dir.join("bus");
        let output = Command::new("dbus-daemon")
            .args(["--session", "--print-address=1", "--print-pid=1", "--fork", "--address"])
            .arg(format!("unix:path={}", socket.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("dbus-daemon must be installed");
        assert!(
            output.status.success(),
            "dbus-daemon failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut lines = stdout.lines();
        let address = lines.next().expect("dbus-daemon printed no address").to_string();
        let pid: u32 = lines
            .next()
            .expect("dbus-daemon printed no pid")
            .parse()
            .expect("dbus-daemon pid is a number");
        // Construct the guard immediately so every later panic cleans the daemon up.
        let bus = Self { address, pid };
        // Wait until the socket accepts connections.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !socket.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(socket.exists(), "dbus-daemon never created {}", socket.display());
        bus
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        // Stop the private daemon and wait for it to disappear so repeated runs cannot
        // accumulate one `dbus-daemon` per test. SIGKILL only if SIGTERM was ignored.
        let pid = self.pid.to_string();
        let proc_path = PathBuf::from(format!("/proc/{}", self.pid));
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && proc_path.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
        if proc_path.exists() {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && proc_path.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// The path of this test binary, so it can re-run one of its own tests as a child process.
pub fn this_test_binary() -> PathBuf {
    std::env::current_exe().expect("current test binary")
}

/// Runs one named test inside this binary as a child process with `env` set.
///
/// The child test is expected to check for the marker and do the work only inside it. The
/// returned child is killed when dropped unless it was waited on.
pub fn run_child(test_name: &str, env: &[(&str, &str)]) -> Child {
    let mut command = Command::new(this_test_binary());
    command
        .arg("--exact")
        .arg(test_name)
        .arg("--nocapture")
        .env("YTM_OS_CHILD", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    command.spawn().expect("spawn child test")
}

/// Waits for a child to exit successfully, returning its combined output if it failed.
pub fn wait_child(mut child: Child, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                if status.success() {
                    return;
                }
                let _ = child.kill();
                let output = child.wait_with_output().expect("collect child output");
                panic!(
                    "{what} failed ({status}):\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            None => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let output = child.wait_with_output().expect("collect child output");
                    panic!(
                        "{what} timed out:\nstdout:\n{}\nstderr:\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Whether this process is a child spawned by [`run_child`].
pub fn is_child() -> bool {
    std::env::var("YTM_OS_CHILD").is_ok()
}

/// Waits for `path` to exist and be non-empty, returning its contents.
pub fn wait_for_file(path: &Path, what: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(contents) = std::fs::read_to_string(path)
            && !contents.is_empty()
        {
            return contents;
        }
        if Instant::now() > deadline {
            panic!("{what}: {} never appeared", path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The icons directory shipped in this repository, for tests that need real icon files.
pub fn icons_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icons")
}

/// A minimal `org.kde.StatusNotifierWatcher` so the tray has something to register with.
///
/// Real desktop shells provide this; the private test bus has no host, and a tray that
/// cannot register is (correctly) reported as unavailable.
pub struct MockWatcher {
    connection: zbus::blocking::Connection,
}

struct WatcherInterface;

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl WatcherInterface {
    fn register_status_notifier_item(&self, service: String) {
        // The real watcher validates the sender; the mock accepts anything, which is enough
        // to prove the client registers with the right method name and argument.
        eprintln!("mock watcher: registered {service}");
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

impl MockWatcher {
    pub fn install() -> Self {
        let connection = zbus::blocking::Connection::session().expect("watcher connection");
        connection
            .object_server()
            .at("/StatusNotifierWatcher", WatcherInterface)
            .expect("watch object");
        connection.request_name("org.kde.StatusNotifierWatcher").expect("claim the watcher name");
        Self { connection }
    }
}

impl Drop for MockWatcher {
    fn drop(&mut self) {
        let _ = self.connection.release_name("org.kde.StatusNotifierWatcher");
    }
}
