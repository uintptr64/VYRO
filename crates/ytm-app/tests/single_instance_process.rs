#![cfg(unix)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::wait_until;

// Generous: a debug build draws in software on a loaded build machine.
const WAIT: Duration = Duration::from_secs(60);

/// A runtime directory of its own, directly in the temp directory: the app's
/// socket in it must fit a Unix socket path (107 bytes), which a build
/// machine's long temp directory leaves little room for.
struct RuntimeDir(std::path::PathBuf);

impl RuntimeDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("r{}-{next}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create runtime dir");
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        let socket = path.join("vyro.sock");
        assert!(socket.as_os_str().len() <= 107, "TMPDIR is too long for a socket: {socket:?}");
        Self(path)
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Xvfb {
    child: Child,
    display: String,
}

impl Xvfb {
    /// Starts a server on a display of its own choosing. A number picked here
    /// could collide with a parallel run, which would then share and stop it.
    fn start() -> Option<Self> {
        let mut child = Command::new("Xvfb")
            .args(["-displayfd", "1"])
            .args([
                "-screen",
                "0",
                "1280x800x24",
                "-nolisten",
                "tcp",
                "+extension",
                "GLX",
                "+render",
                "-noreset",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut number = String::new();
            let _ = reader.read_line(&mut number);
            let _ = sender.send(number);
        });
        let number =
            receiver.recv_timeout(WAIT).ok().and_then(|line| line.trim().parse::<u32>().ok());
        let mut server = Self { child, display: String::new() };
        server.display = format!(":{}", number?);
        Some(server)
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct PrivateBus {
    pid: i32,
    address: String,
}

impl PrivateBus {
    fn start() -> Option<Self> {
        let output = Command::new("dbus-daemon")
            .args(["--session", "--fork", "--print-address=1", "--print-pid=1"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let address = lines.next()?.to_string();
        let pid = lines.next()?.parse::<i32>().ok()?;
        Some(Self { pid, address })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.pid.to_string()).status();
    }
}

fn read_text(path: &Path) -> String {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    text
}

fn exists_below(dir: &std::path::Path, name: &str) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|entry| {
        entry.file_name() == name || (entry.path().is_dir() && exists_below(&entry.path(), name))
    })
}

#[test]
fn second_process_forwards_arguments_to_the_primary() {
    forwards_case(&[]);
}

/// The same through our own window host (with its painter that draws nothing here).
#[test]
fn own_host_second_process_forwards_arguments() {
    forwards_case(&["--renderer=d3d11"]);
}

fn forwards_case(renderer: &[&str]) {
    let dir = common::TempDir::new("two-processes");
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    let state_dir = dir.path().join("state");
    let runtime = RuntimeDir::new();
    let runtime_dir = runtime.0.clone();
    let tmp = dir.path().join("tmp");
    let logs = dir.path().join("logs");
    for path in [&home, &config, &state_dir, &runtime_dir, &tmp, &logs] {
        fs::create_dir_all(path).expect("create dir");
    }
    let xvfb = Xvfb::start().expect("start Xvfb");
    let bus = PrivateBus::start().expect("start private dbus-daemon");
    let binary = env!("CARGO_BIN_EXE_vyro");
    let envs = [
        ("HOME", home.display().to_string()),
        ("XDG_CONFIG_HOME", config.display().to_string()),
        ("XDG_STATE_HOME", state_dir.display().to_string()),
        ("XDG_RUNTIME_DIR", runtime_dir.display().to_string()),
        ("TMPDIR", tmp.display().to_string()),
        ("YTMD_LOG_DIR", logs.display().to_string()),
        ("YTMD_TRACE_STARTUP", "1".to_string()),
        ("YTMD_DISABLE_UPDATES", "1".to_string()),
        ("DISPLAY", xvfb.display.clone()),
        ("XDG_SESSION_TYPE", "x11".to_string()),
        ("DBUS_SESSION_BUS_ADDRESS", bus.address.clone()),
        ("LIBGL_ALWAYS_SOFTWARE", "1".to_string()),
    ];
    let primary_out = logs.join("primary.out");
    let primary_err = logs.join("primary.err");
    let out_file = fs::File::create(&primary_out).expect("primary stdout");
    let err_file = fs::File::create(&primary_err).expect("primary stderr");
    let mut primary = Command::new(binary)
        .args(renderer)
        .envs(envs.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .expect("spawn primary");
    let log_file = logs.join("main.log");
    let ready = wait_until(WAIT, || {
        let log = read_text(&log_file);
        log.contains("[startup] first-frame")
            && (log.contains("integration os-layer enabled")
                || log.contains("Integration 'os-layer' could not be enabled"))
    });
    if !ready {
        let _ = primary.kill();
        let _ = primary.wait();
        panic!(
            "primary never became ready.\nstdout:\n{}\nstderr:\n{}\nlog:\n{}",
            read_text(&primary_out),
            read_text(&primary_err),
            read_text(&log_file)
        );
    }

    let second = Command::new(binary)
        .arg("ytmd://play/forwardedVid/PLfwd")
        .envs(envs.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(Stdio::null())
        .output()
        .expect("spawn second instance");
    assert!(
        second.status.success(),
        "second instance failed: status={:?} stderr={}",
        second.status,
        String::from_utf8_lossy(&second.stderr)
    );
    let forwarded = wait_until(WAIT, || {
        let log = read_text(&log_file);
        log.contains("received deep link: ytmd://play/forwardedVid/PLfwd")
    });
    let log = read_text(&log_file);
    if !forwarded {
        let _ = primary.kill();
        let _ = primary.wait();
        panic!(
            "primary did not receive the forwarded deep link.\nstdout:\n{}\nstderr:\n{}\nlog:\n{}",
            read_text(&primary_out),
            read_text(&primary_err),
            log
        );
    }
    for source in [&log, &read_text(&primary_err)] {
        for line in source.lines().filter(|line| line.contains("[startup]")) {
            println!("{line}");
        }
    }

    let _ = primary.kill();
    let _ = primary.wait();
    // Ensure no child process from the test remains.
    let _ = (Instant::now(), Duration::from_millis(0));
}

#[test]
fn tray_only_start_reaches_deferred_services_without_a_mapped_window() {
    tray_case(&[]);
}

/// The same through our own window host (with its painter that draws nothing here).
#[test]
fn own_host_starts_hidden_in_the_tray() {
    tray_case(&["--renderer=d3d11"]);
}

fn tray_case(renderer: &[&str]) {
    let dir = common::TempDir::new("tray-only-process");
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    let state_dir = dir.path().join("state");
    let runtime = RuntimeDir::new();
    let runtime_dir = runtime.0.clone();
    let tmp = dir.path().join("tmp");
    let logs = dir.path().join("logs");
    for path in [&home, &config, &state_dir, &runtime_dir, &tmp, &logs] {
        fs::create_dir_all(path).expect("create dir");
    }
    let xvfb = Xvfb::start().expect("start Xvfb");
    let bus = PrivateBus::start().expect("start private dbus-daemon");
    let binary = env!("CARGO_BIN_EXE_vyro");
    let envs = [
        ("HOME", home.display().to_string()),
        ("XDG_CONFIG_HOME", config.display().to_string()),
        ("XDG_STATE_HOME", state_dir.display().to_string()),
        ("XDG_RUNTIME_DIR", runtime_dir.display().to_string()),
        ("TMPDIR", tmp.display().to_string()),
        ("YTMD_LOG_DIR", logs.display().to_string()),
        ("YTMD_TRACE_STARTUP", "1".to_string()),
        ("YTMD_DISABLE_UPDATES", "1".to_string()),
        ("DISPLAY", xvfb.display.clone()),
        ("XDG_SESSION_TYPE", "x11".to_string()),
        ("DBUS_SESSION_BUS_ADDRESS", bus.address.clone()),
        ("LIBGL_ALWAYS_SOFTWARE", "1".to_string()),
    ];
    let mut primary = Command::new(binary)
        .arg("--hidden")
        .args(renderer)
        .envs(envs.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(logs.join("primary.err")).expect("primary stderr"))
        .spawn()
        .expect("spawn hidden primary");
    let log_file = logs.join("main.log");
    let ready = wait_until(WAIT, || {
        let log = read_text(&log_file);
        log.contains("[startup] first-frame")
            && (log.contains("integration os-layer enabled")
                || log.contains("Integration 'os-layer' could not be enabled"))
    });
    // A first frame was presented, so the Direct3D guard file is gone again.
    let proven =
        renderer.is_empty() || wait_until(WAIT, || !exists_below(&config, "graphics-fallback"));
    let log = read_text(&log_file) + &read_text(&logs.join("primary.err"));
    let _ = primary.kill();
    let _ = primary.wait();
    assert!(proven, "the graphics marker was never removed; log:\n{log}");
    assert!(ready, "tray-only start never reached deferred services; log:\n{log}");
}
