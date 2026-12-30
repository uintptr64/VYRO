#![cfg(target_os = "linux")]

//! The autostart entry, written and read back against a temporary `HOME`.
//!
//! The child process runs with `HOME` and `XDG_CONFIG_HOME` pointing at a temporary
//! directory, so the real account's `~/.config/autostart` is never touched. The test asserts
//! the exact file contents (the XDG desktop entry the desktop's own startup editor shows)
//! and that disabling removes it.

mod common;

use common::{MockWatcher, PrivateBus, TempDir, icons_dir, is_child, run_child, wait_child};

#[test]
fn the_protocol_handler_is_registered_and_removed_in_a_temporary_home() {
    if is_child() {
        return;
    }
    let home = TempDir::new("protocol");
    let child = run_child(
        "protocol_child_registers_the_scheme",
        &[
            ("HOME", home.path().to_str().unwrap()),
            ("XDG_DATA_HOME", home.path().join(".local/share").to_str().unwrap()),
        ],
    );
    wait_child(child, "the protocol child");
}

/// The child half: the desktop entry declares the scheme and points at the executable.
#[test]
fn protocol_child_registers_the_scheme() {
    if !is_child() {
        return;
    }
    let home = std::env::var("HOME").expect("HOME");
    assert!(
        home.contains("ytm-os-test-protocol"),
        "refusing to write outside a temporary HOME: {home}"
    );
    let handler = ytm_os::ProtocolHandler::new();
    let initial = handler.state().expect("read state");
    assert!(!initial.registered);
    assert!(initial.location.unwrap().starts_with(&home));

    // No `xdg-mime` may be installed on a bare box; the entry alone is still the part the
    // desktop reads, so accept either outcome and assert on the file contents.
    let executable = std::path::Path::new("/usr/bin/vyro");
    let _ = handler.register(executable);
    let location = home.clone() + "/.local/share/applications/vyro.desktop";
    let contents = std::fs::read_to_string(&location).expect("the desktop entry must exist");
    assert!(contents.contains("MimeType=x-scheme-handler/ytmd;"), "{contents}");
    assert!(contents.contains("Exec=\"/usr/bin/vyro\" %u"), "{contents}");
    assert!(contents.contains("NoDisplay=true"), "{contents}");

    let removed = handler.unregister().expect("unregister");
    assert!(!removed.registered);
    assert!(!std::path::Path::new(&location).exists(), "unregistering must remove the entry");
}

#[test]
fn autostart_writes_and_removes_the_xdg_entry_in_a_temporary_home() {
    if is_child() {
        return;
    }
    let home = TempDir::new("autostart");
    let child = run_child(
        "autostart_child_writes_the_entry",
        &[
            ("HOME", home.path().to_str().unwrap()),
            ("XDG_CONFIG_HOME", home.path().join(".config").to_str().unwrap()),
        ],
    );
    wait_child(child, "the autostart child");
}

/// The child half: everything here happens under the temporary `HOME` it was given.
#[test]
fn autostart_child_writes_the_entry() {
    if !is_child() {
        return;
    }
    let home = std::env::var("HOME").expect("HOME");
    // refuse to run against a real home directory
    assert!(
        home.contains("ytm-os-test-autostart"),
        "refusing to write outside a temporary HOME: {home}"
    );

    let autostart = ytm_os::Autostart::new();
    let initial = autostart.state().expect("read state");
    assert!(!initial.enabled);
    let location = initial.location.clone().expect("the path is always known");
    assert!(location.starts_with(&home), "{} must be under {home}", location.display());
    assert_eq!(location.file_name().and_then(|name| name.to_str()), Some("vyro.desktop"));
    assert!(!location.exists());

    let executable = std::path::Path::new("/usr/bin/vyro");
    let enabled = autostart.set_enabled(true, executable).expect("enable");
    assert!(enabled.enabled);
    let contents = std::fs::read_to_string(&location).expect("the entry must exist");
    assert!(contents.contains("[Desktop Entry]"), "{contents}");
    assert!(contents.contains("Type=Application"), "{contents}");
    assert!(contents.contains("Name=VYRO"), "{contents}");
    assert!(contents.contains("Exec=\"/usr/bin/vyro\""), "{contents}");
    assert!(contents.contains("Terminal=false"), "{contents}");
    assert!(contents.contains("X-GNOME-Autostart-enabled=true"), "{contents}");

    let state = autostart.state().expect("re-read state");
    assert!(state.enabled, "the entry must read back as enabled");
    assert_eq!(state.executable.as_deref(), Some(executable));

    // Enabling again must be a no-op that does not rewrite the file.
    let before = std::fs::metadata(&location).expect("metadata").modified().ok();
    let again = autostart.set_enabled(true, executable).expect("enable twice");
    assert!(again.enabled);
    let after = std::fs::metadata(&location).expect("metadata").modified().ok();
    assert_eq!(before, after, "an unchanged entry must not be rewritten");

    let disabled = autostart.set_enabled(false, executable).expect("disable");
    assert!(!disabled.enabled);
    assert!(!location.exists(), "disabling must remove the entry");
    assert!(!autostart.state().expect("state after disable").enabled);

    // Disabling again is idempotent.
    assert!(!autostart.set_enabled(false, executable).expect("disable twice").enabled);
}

#[test]
fn f068_f106_os_layer_apply_config_reconciles_start_on_boot_on_every_change() {
    if is_child() {
        return;
    }
    let dir = TempDir::new("autostart-config");
    let bus = PrivateBus::start(dir.path());
    let child = run_child(
        "f068_f106_child_os_layer_reconciles_start_on_boot",
        &[
            ("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str()),
            ("HOME", dir.path().to_str().unwrap()),
            ("XDG_CONFIG_HOME", dir.path().join("config").to_str().unwrap()),
            ("XDG_RUNTIME_DIR", dir.path().to_str().unwrap()),
            ("XDG_SESSION_TYPE", "wayland"),
        ],
    );
    wait_child(child, "the autostart config child");
}

#[test]
fn f068_f106_child_os_layer_reconciles_start_on_boot() {
    if !is_child() {
        return;
    }
    let home = std::env::var("HOME").expect("HOME");
    assert!(
        home.contains("ytm-os-test-autostart-config"),
        "refusing to write outside a temporary HOME: {home}"
    );
    let _watcher = MockWatcher::install();
    let executable = std::path::PathBuf::from("/usr/bin/vyro");
    let layer = ytm_os::OsLayer::new(ytm_os::OsLayerConfig {
        tray_icon_style: 1,
        icons_dir: Some(icons_dir()),
        start_on_boot: false,
        enhanced_media: false,
        notify_on_song_change: false,
        progress_in_taskbar: false,
        executable: executable.clone(),
        window: None,
        ..ytm_os::OsLayerConfig::default()
    });
    use ytm_core::Integration;
    layer.enable().expect("enable OS layer");
    let autostart = ytm_os::Autostart::new();
    let location = autostart.state().expect("state").location.expect("autostart path");
    assert!(!location.exists(), "startOnBoot=false must not create a login item");

    // F068: applying startOnBoot=true via OsLayerConfig creates the login item.
    layer
        .apply_config(ytm_os::OsLayerConfig { start_on_boot: true, ..layer.config() })
        .expect("reconcile startOnBoot=true");
    assert!(location.exists(), "the login item must be created when startOnBoot turns on");
    let contents = std::fs::read_to_string(&location).expect("login item");
    assert!(contents.contains("Exec=\"/usr/bin/vyro\""), "{contents}");

    // F106: an unrelated settings change re-reconciles and leaves the login item correct.
    layer
        .apply_config(ytm_os::OsLayerConfig { dark_theme: true, ..layer.config() })
        .expect("reconcile unrelated change");
    assert!(location.exists(), "an unrelated settings change must not drop the login item");
    assert_eq!(
        std::fs::read_to_string(&location).expect("login item"),
        contents,
        "the idempotent reconcile must not churn the entry"
    );

    layer
        .apply_config(ytm_os::OsLayerConfig { start_on_boot: false, ..layer.config() })
        .expect("reconcile startOnBoot=false");
    assert!(!location.exists(), "turning startOnBoot off must remove the login item");
    layer.disable().expect("disable");
}
