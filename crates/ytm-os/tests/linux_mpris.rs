#![cfg(target_os = "linux")]

//! MPRIS and the Linux tray, over a private session bus.
//!
//! The test process itself does nothing: it starts a private `dbus-daemon` and re-runs one
//! test of this binary as a child with `DBUS_SESSION_BUS_ADDRESS`, `HOME` and
//! `XDG_RUNTIME_DIR` pointing into a temporary directory. The child installs the real
//! `OsLayer` (tray + MPRIS) against a mock `StatusNotifierWatcher`, then makes **real D-Bus
//! method calls and property reads** as a client would.

mod common;

use common::{MockWatcher, PrivateBus, TempDir, icons_dir, is_child, run_child, wait_child};

#[test]
fn mpris_answers_real_dbus_calls_over_a_private_session_bus() {
    if is_child() {
        return;
    }
    let dir = TempDir::new("mpris");
    let bus = PrivateBus::start(dir.path());
    let child = run_child(
        "mpris_child_installs_the_layer_and_answers_dbus",
        &[
            ("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str()),
            ("HOME", dir.path().to_str().unwrap()),
            ("XDG_CONFIG_HOME", dir.path().join("config").to_str().unwrap()),
            ("XDG_RUNTIME_DIR", dir.path().to_str().unwrap()),
            // Not X11: the shortcut backend must report "unavailable" rather than grabbing
            // keys, and the default table has nothing bound anyway.
            ("XDG_SESSION_TYPE", "wayland"),
        ],
    );
    wait_child(child, "the MPRIS child");
}

/// The child half: runs with a private bus and a temporary `HOME`.
///
/// Everything it asserts is what an external client (`playerctl`, a GNOME widget, a
/// Bluetooth stack) would see; nothing reads the crate's internals.
#[test]
fn mpris_child_installs_the_layer_and_answers_dbus() {
    if !is_child() {
        return;
    }
    let _watcher = MockWatcher::install();
    let layer = ytm_os::OsLayer::new(ytm_os::OsLayerConfig {
        tray_icon_style: 1,
        icons_dir: Some(icons_dir()),
        start_on_boot: false,
        enhanced_media: true,
        notify_on_song_change: false,
        progress_in_taskbar: false,
        executable: std::path::PathBuf::from("/usr/bin/vyro"),
        window: None,
        ..ytm_os::OsLayerConfig::default()
    });
    use ytm_core::Integration;
    layer.enable().expect("the OS layer must install on a private bus with a watcher");
    assert!(layer.is_enabled());
    assert!(ytm_os::tray::is_installed(), "the tray must be installed");
    assert!(ytm_os::media::is_installed(), "MPRIS must be installed");

    // --- push a playing track through the public API -------------------------------
    let state = playing_state();
    layer.update_player_state(&state).expect("push player state");

    let client = zbus::blocking::Connection::session().expect("client connection");
    let proxy = zbus::blocking::Proxy::new(
        &client,
        "org.mpris.MediaPlayer2.vyro",
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .expect("MPRIS proxy: the bus name must exist");

    // --- property reads -----------------------------------------------------------
    let status: String = proxy.get_property("PlaybackStatus").expect("PlaybackStatus");
    assert_eq!(status, "Playing");
    let volume: f64 = proxy.get_property("Volume").expect("Volume");
    assert!((volume - 0.55).abs() < 1e-9, "volume {volume}");
    let position: i64 = proxy.get_property("Position").expect("Position");
    assert_eq!(position, 42_500_000);
    let loop_status: String = proxy.get_property("LoopStatus").expect("LoopStatus");
    assert_eq!(loop_status, "Track");
    let shuffle: bool = proxy.get_property("Shuffle").expect("Shuffle");
    assert!(shuffle);
    let can_seek: bool = proxy.get_property("CanSeek").expect("CanSeek");
    assert!(can_seek);

    let metadata: std::collections::HashMap<String, zbus::zvariant::OwnedValue> =
        proxy.get_property("Metadata").expect("Metadata");
    let title: String = metadata["xesam:title"].clone().try_into().expect("title is a string");
    assert_eq!(title, "Test Song");
    let artists: Vec<String> =
        metadata["xesam:artist"].clone().try_into().expect("artist is a string array");
    assert_eq!(artists, vec!["Test Artist".to_string()]);
    let length: i64 = metadata["mpris:length"].clone().try_into().expect("length is i64");
    assert_eq!(length, 200_000_000);
    let track_id: zbus::zvariant::ObjectPath<'_> =
        metadata["mpris:trackid"].clone().try_into().expect("trackid is an object path");
    assert_eq!(track_id.as_str(), "/app/vyro/track/vidTEST");

    // --- the root interface -------------------------------------------------------
    let root = zbus::blocking::Proxy::new(
        &client,
        "org.mpris.MediaPlayer2.vyro",
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2",
    )
    .expect("root proxy");
    let identity: String = root.get_property("Identity").expect("Identity");
    assert_eq!(identity, "VYRO");
    let can_quit: bool = root.get_property("CanQuit").expect("CanQuit");
    assert!(!can_quit, "the front end owns quitting");

    // --- real method calls reach the front end -----------------------------------
    let _: () = proxy.call("PlayPause", &()).expect("PlayPause");
    let _: () = proxy.call("Next", &()).expect("Next");
    let _: () = proxy.call("Previous", &()).expect("Previous");
    let _: () = proxy.call("Stop", &()).expect("Stop");
    let _: () = proxy.call("Seek", &(-30_000_000i64)).expect("Seek backwards");
    let _: () = proxy.call("Seek", &(500_000_000i64)).expect("Seek past the end");
    let _: () = proxy
        .call(
            "SetPosition",
            &(
                zbus::zvariant::ObjectPath::try_from("/app/vyro/track/vidTEST").unwrap(),
                10_000_000i64,
            ),
        )
        .expect("SetPosition");
    let _: () = proxy.set_property("Volume", 0.25f64).expect("set Volume");
    // A relative seek past the end must mean `next` when the front end translates it.
    let requests = collect_requests(&layer);
    let controls: Vec<ytm_os::MediaControl> = requests
        .iter()
        .filter_map(|request| match request {
            ytm_os::OsRequest::Media(control) => Some(*control),
            _ => None,
        })
        .collect();
    assert!(controls.contains(&ytm_os::MediaControl::PlayPause), "{controls:?}");
    assert!(controls.contains(&ytm_os::MediaControl::Next), "{controls:?}");
    assert!(controls.contains(&ytm_os::MediaControl::Previous), "{controls:?}");
    // MPRIS `Stop` arrives as `MediaControl::Stop`, which translates to `Pause` (§19).
    assert!(controls.contains(&ytm_os::MediaControl::Stop), "Stop must be reported");
    assert_eq!(
        ytm_os::MediaControl::Stop.to_commands(&playing_state()),
        ytm_os::MediaOutcome::Command(ytm_core::Command::Pause)
    );
    assert!(controls.contains(&ytm_os::MediaControl::SeekBy(-30.0)), "{controls:?}");
    assert!(controls.contains(&ytm_os::MediaControl::SeekBy(500.0)), "{controls:?}");
    assert!(controls.contains(&ytm_os::MediaControl::SeekTo(10.0)), "{controls:?}");
    assert!(
        controls.iter().any(|control| matches!(control, ytm_os::MediaControl::SetVolume(v) if (v - 0.25).abs() < 1e-9)),
        "{controls:?}"
    );

    // --- the tray's dbusmenu exposes the pinned labels ---------------------------
    let menu = zbus::blocking::Proxy::new(
        &client,
        format!("org.kde.StatusNotifierItem-{}-1", std::process::id()),
        "/MenuBar",
        "com.canonical.dbusmenu",
    )
    .expect("dbusmenu proxy");
    // `GetLayout` returns `(u(ia{sv}av))`, a dynamic structure zbus cannot deserialize into
    // a tuple; the reply is checked as raw fields instead. `GetGroupProperties` below is
    // the typed route to the same labels.
    let layout_reply =
        menu.call_method("GetLayout", &(0i32, -1i32, Vec::<String>::new())).expect("GetLayout");
    assert_eq!(
        layout_reply.body().signature().to_string(),
        "(u(ia{sv}av))",
        "GetLayout must answer with `(revision, (id, properties, children))`"
    );
    let grouped: Vec<(i32, std::collections::HashMap<String, zbus::zvariant::OwnedValue>)> = menu
        .call("GetGroupProperties", &((1..=8i32).collect::<Vec<i32>>(), Vec::<String>::new()))
        .expect("GetGroupProperties");
    let mut labels = Vec::new();
    for (id, properties) in &grouped {
        assert!(properties.get("visible").is_some(), "entry {id} has no visible flag");
        match properties.get("label") {
            Some(label) => {
                let label: String = label.clone().try_into().expect("label is a string");
                labels.push(label);
            }
            None => labels.push("---".to_string()),
        }
    }
    assert_eq!(
        labels,
        vec!["VYRO", "---", "Show/Hide Window", "Play/Pause", "Previous", "Next", "---", "Quit",]
    );
    // The heading is disabled, the actions are enabled.
    let heading = &grouped[0].1;
    let enabled: bool = heading["enabled"].clone().try_into().expect("enabled is a bool");
    assert!(!enabled, "the VYRO heading must be disabled");
    let next = &grouped[5].1;
    let enabled: bool = next["enabled"].clone().try_into().expect("enabled is a bool");
    assert!(enabled);
    // Clicking "Next" (id 6) must queue that tray action.
    let _: () = menu
        .call("Event", &(6i32, "clicked", zbus::zvariant::Value::from(0i32), 0u32))
        .expect("Event");
    assert!(
        collect_requests(&layer)
            .contains(&ytm_os::OsRequest::TrayAction(ytm_os::tray::TrayAction::Next)),
        "a dbusmenu click must reach the front end"
    );

    // The StatusNotifierItem itself is on the bus with the right title and icon.
    let item = zbus::blocking::Proxy::new(
        &client,
        format!("org.kde.StatusNotifierItem-{}-1", std::process::id()),
        "/StatusNotifierItem",
        "org.kde.StatusNotifierItem",
    )
    .expect("SNI proxy");
    let title: String = item.get_property("Title").expect("Title");
    assert_eq!(title, "VYRO");
    let icon_name: String = item.get_property("IconName").expect("IconName");
    assert_eq!(icon_name, "vyro_white");
    let menu_path: zbus::zvariant::ObjectPath<'_> = item.get_property("Menu").expect("Menu");
    assert_eq!(menu_path.as_str(), "/MenuBar");

    // A left click on the icon is the original's `mainWindow.showAndFocus()` (§20, F322).
    let _: () = item.call("Activate", &(0i32, 0i32)).expect("Activate");
    assert!(
        collect_requests(&layer).contains(&ytm_os::OsRequest::TrayIconClicked),
        "an SNI Activate must reach the front end"
    );

    // A theme flip re-selects the icon and tells the host (§20, F321). The style here is
    // "white", so the name stays `vyro_white`; what matters is that the change is reported
    // and the icon republished rather than going stale. Setting the theme it already has is
    // a no-op on purpose.
    assert!(layer.set_dark_theme(false).is_ok());
    assert!(
        !collect_requests(&layer).contains(&ytm_os::OsRequest::ThemeChanged { dark: false }),
        "an unchanged theme must not be reported"
    );
    layer.set_dark_theme(true).expect("theme flip to dark");
    let icon_after: String = item.get_property("IconName").expect("IconName after theme flip");
    assert_eq!(icon_after, "vyro_white");
    assert!(
        collect_requests(&layer).contains(&ytm_os::OsRequest::ThemeChanged { dark: true }),
        "a theme flip must be reported"
    );

    // F085: changing `enhancedMediaServiceEnabled` while the layer is enabled must
    // uninstall/reinstall the live media service, not wait for a restart.
    layer
        .apply_config(ytm_os::OsLayerConfig { enhanced_media: false, ..layer.config() })
        .expect("toggle enhanced media off");
    assert!(!ytm_os::media::is_installed(), "toggling enhanced media off uninstalls MPRIS");
    let media_gone = zbus::blocking::Proxy::new(
        &client,
        "org.mpris.MediaPlayer2.vyro",
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .expect("proxy construction does not touch the bus");
    assert!(
        media_gone.get_property::<String>("PlaybackStatus").is_err(),
        "the MPRIS bus name must be released when the setting turns off"
    );
    layer
        .apply_config(ytm_os::OsLayerConfig { enhanced_media: true, ..layer.config() })
        .expect("toggle enhanced media on");
    assert!(ytm_os::media::is_installed(), "toggling enhanced media on re-installs MPRIS");
    let media_back = zbus::blocking::Proxy::new(
        &client,
        "org.mpris.MediaPlayer2.vyro",
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .expect("proxy construction does not touch the bus");
    assert_eq!(
        media_back.get_property::<String>("PlaybackStatus").expect("PlaybackStatus back"),
        "Playing"
    );

    // --- `integrations.enhancedMediaServiceEnabled = false` removes the service ----
    layer.disable().expect("disable before the media-service toggle");
    layer
        .apply_config(ytm_os::OsLayerConfig { enhanced_media: false, ..layer.config() })
        .expect("apply config");
    layer.enable().expect("enable with the media service off");
    assert!(
        !ytm_os::media::is_installed(),
        "the media service must not be created when the setting is off (F085)"
    );
    assert!(ytm_os::tray::is_installed(), "the tray is independent of the media setting");

    // --- the MPRIS service disappears on disable --------------------------------
    layer.disable().expect("disable");
    assert!(!ytm_os::media::is_installed());
    assert!(!ytm_os::tray::is_installed());
    let gone = zbus::blocking::Proxy::new(
        &client,
        "org.mpris.MediaPlayer2.vyro",
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .expect("proxy construction does not touch the bus");
    assert!(
        gone.get_property::<String>("PlaybackStatus").is_err(),
        "the bus name must be released on disable"
    );
}

#[test]
fn f321_tray_theme_refresh_reselects_the_automatic_icon() {
    if is_child() {
        return;
    }
    let dir = TempDir::new("tray-theme");
    let bus = PrivateBus::start(dir.path());
    let child = run_child(
        "f321_child_tray_theme_refresh_reselects_the_automatic_icon",
        &[
            ("DBUS_SESSION_BUS_ADDRESS", bus.address.as_str()),
            ("HOME", dir.path().to_str().unwrap()),
            ("XDG_CONFIG_HOME", dir.path().join("config").to_str().unwrap()),
            ("XDG_RUNTIME_DIR", dir.path().to_str().unwrap()),
            ("XDG_SESSION_TYPE", "wayland"),
        ],
    );
    wait_child(child, "the tray theme child");
}

#[test]
fn f321_child_tray_theme_refresh_reselects_the_automatic_icon() {
    if !is_child() {
        return;
    }
    let _watcher = MockWatcher::install();
    let layer = ytm_os::OsLayer::new(ytm_os::OsLayerConfig {
        tray_icon_style: 0,
        icons_dir: Some(icons_dir()),
        dark_theme: false,
        start_on_boot: false,
        enhanced_media: false,
        notify_on_song_change: false,
        progress_in_taskbar: false,
        executable: std::path::PathBuf::from("/usr/bin/vyro"),
        window: None,
        ..ytm_os::OsLayerConfig::default()
    });
    use ytm_core::Integration;
    layer.enable().expect("enable tray layer");
    let client = zbus::blocking::Connection::session().expect("client connection");
    let read_icon = |client: &zbus::blocking::Connection| -> String {
        let item = zbus::blocking::Proxy::new(
            client,
            format!("org.kde.StatusNotifierItem-{}-1", std::process::id()),
            "/StatusNotifierItem",
            "org.kde.StatusNotifierItem",
        )
        .expect("SNI proxy");
        item.get_property("IconName").expect("IconName")
    };
    // Auto mode with a light system theme picks the black icon (spec §20).
    assert_eq!(read_icon(&client), "vyro_black");
    layer.set_dark_theme(true).expect("flip to dark");
    assert_eq!(read_icon(&client), "vyro_white", "dark theme must re-select the white tray icon");
    assert!(
        collect_requests(&layer).contains(&ytm_os::OsRequest::ThemeChanged { dark: true }),
        "the theme flip must also be reported to the front end"
    );
    layer.set_dark_theme(false).expect("flip back to light");
    assert_eq!(read_icon(&client), "vyro_black");
    layer.disable().expect("disable");
}

/// Drains the layer's queue, retrying briefly because D-Bus dispatch happens on zbus's own
/// thread and may land microseconds after the method call returned.
fn collect_requests(layer: &ytm_os::OsLayer) -> Vec<ytm_os::OsRequest> {
    let mut collected = Vec::new();
    for _ in 0..100 {
        collected.extend(layer.pump());
        if !collected.is_empty() {
            // One extra pass so several requests dispatched together are all seen, but the
            // queue must stay quiet afterwards for the caller to be deterministic.
            std::thread::sleep(std::time::Duration::from_millis(10));
            let extra = layer.pump();
            if extra.is_empty() {
                break;
            }
            collected.extend(extra);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    collected
}

/// The state the child pushes: playing, mid-track, shuffled, repeating one.
fn playing_state() -> ytm_core::PlayerState {
    let mut track = ytm_core::Track::placeholder("vidTEST");
    track.title = "Test Song".into();
    track.author = "Test Artist".into();
    track.album = Some(ytm_core::Album { id: "MPRE1".into(), text: "Test Album".into() });
    track.duration_seconds = 200;
    track.metadata_filled = true;
    track.thumbnails = vec![
        ytm_core::Thumbnail { url: "https://img/small.jpg".into(), width: 120, height: 120 },
        ytm_core::Thumbnail { url: "https://img/big.jpg".into(), width: 544, height: 544 },
    ];
    ytm_core::PlayerState {
        track_state: ytm_core::VideoState::Playing,
        video_progress: 42.5,
        volume: 55,
        track: Some(track),
        queue: Some(ytm_core::Queue {
            shuffle_enabled: true,
            repeat_mode: ytm_core::RepeatMode::One,
            ..ytm_core::Queue::default()
        }),
        ..ytm_core::PlayerState::default()
    }
}
