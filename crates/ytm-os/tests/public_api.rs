//! The public, platform-neutral surface: deep-link parsing (including hostile input), the
//! tray menu model, the accelerator grammar's native translation, the media-control
//! translation and the external-link allow-list.
//!
//! These are the parts that must behave identically on Linux, Windows and macOS, so they
//! are tested through the public API rather than the internals.

use ytm_core::{Command, NavigateTarget, PlayerState, RepeatMode, Track, VideoState};
use ytm_os::external::{ExternalLinkPolicy, ExternalLinkVerdict};
use ytm_os::tray::{TOOLTIP, TrayAction, TrayIcon, TrayMenuItem};
use ytm_os::{
    DeepLink, DeepLinkError, MediaControl, MediaOutcome, OsLayer, OsLayerConfig, OsRequest,
};

#[test]
fn deep_links_parse_to_the_navigate_command_the_spec_describes() {
    let link = DeepLink::parse("ytmd://play/dQw4w9WgXcQ").expect("video only");
    assert_eq!(link.to_string(), "ytmd://play/dQw4w9WgXcQ");
    assert_eq!(
        link.to_command(),
        Command::Navigate(NavigateTarget {
            video_id: "dQw4w9WgXcQ".into(),
            playlist_id: None,
            as_video: false
        })
    );

    let link = DeepLink::parse("ytmd://play/dQw4w9WgXcQ/PLabc-123_x").expect("with playlist");
    match &link {
        DeepLink::Play { video_id, playlist_id } => {
            assert_eq!(video_id, "dQw4w9WgXcQ");
            assert_eq!(playlist_id.as_deref(), Some("PLabc-123_x"));
        }
    }
    assert_eq!(link.to_string(), "ytmd://play/dQw4w9WgXcQ/PLabc-123_x");

    // The canonical builder the Discord presence uses round-trips.
    assert_eq!(DeepLink::play_url("abc", None), "ytmd://play/abc");
    assert_eq!(DeepLink::play_url("abc", Some("PL1")), "ytmd://play/abc/PL1");
    assert_eq!(
        DeepLink::parse(&DeepLink::play_url("abc", Some("PL1"))).unwrap().to_string(),
        "ytmd://play/abc/PL1"
    );
}

#[test]
fn hostile_deep_links_are_refused_without_panicking() {
    // Every one of these is something a web page, a shell script or a bug can hand a
    // protocol handler. None may reach the player.
    let hostile = [
        "",
        "   ",
        "ytmd://",
        "ytmd://play",
        "ytmd://play/",
        "ytmd://play//",
        "ytmd://queue/abc",
        "ytmd://settings",
        "javascript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "file:///etc/passwd",
        "https://music.youtube.com/watch?v=abc",
        "ytmd://play/%00",
        "ytmd://play/../../etc/passwd",
        "ytmd://play/$(rm -rf ~)",
        "ytmd://play/a;id",
        "ytmd://play/a%2Fb",
        "ytmd://play/a b",
        "ytmd://play/\u{1F600}",
    ];
    for url in hostile {
        let parsed = DeepLink::parse(url);
        assert!(parsed.is_err(), "{url:?} must be refused, got {parsed:?}");
        // The rejections are specific enough to log usefully.
        let error = parsed.unwrap_err();
        match error {
            DeepLinkError::NotOurScheme(_)
            | DeepLinkError::UnknownRoute(_)
            | DeepLinkError::MissingArgument(_, _)
            | DeepLinkError::InvalidArgument(_, _)
            | DeepLinkError::TooLong => {}
        }
    }
    // …and the layer turns each one into a *reported* rejection, never a panic.
    let layer = OsLayer::new(OsLayerConfig::default());
    for url in hostile {
        match layer.handle_deep_link(url) {
            OsRequest::DeepLinkRejected(_) => {}
            other => panic!("{url:?} should be rejected, got {other:?}"),
        }
    }
    assert_eq!(layer.pump().len(), hostile.len());
}

#[test]
fn a_command_line_like_a_second_launch_is_handled() {
    let layer = OsLayer::new(OsLayerConfig::default());
    // The original took the last argv element "whatever it is"; we take the last `ytmd://`
    // argument, so a stray path cannot become a navigation.
    let request = layer.handle_command_line([
        "/usr/bin/vyro",
        "--autostart",
        "ytmd://play/abc/PL1",
        "/tmp/somewhere",
    ]);
    assert!(matches!(request, Some(OsRequest::DeepLink(_))));
    let requests = layer.pump();
    assert_eq!(requests.len(), 1);
    match &requests[0] {
        OsRequest::DeepLink(link) => assert_eq!(
            link.to_command(),
            Command::Navigate(NavigateTarget {
                video_id: "abc".into(),
                playlist_id: Some("PL1".into()),
                as_video: false
            })
        ),
        other => panic!("expected a deep link, got {other:?}"),
    }
    assert!(layer.handle_command_line(["--no-link"]).is_none());
}

#[test]
fn the_tray_menu_is_the_pinned_model() {
    let layer = OsLayer::new(OsLayerConfig::default());
    let labels: Vec<String> = layer
        .tray_menu()
        .into_iter()
        .map(|item| match item {
            TrayMenuItem::Heading(label) => format!("[{label}]"),
            TrayMenuItem::Action { label, .. } => label.to_string(),
            TrayMenuItem::Separator => "---".to_string(),
        })
        .collect();
    assert_eq!(
        labels,
        vec!["[VYRO]", "---", "Show/Hide Window", "Play/Pause", "Previous", "Next", "---", "Quit",]
    );
    assert_eq!(TOOLTIP, "VYRO");

    // Every action that maps to a player command maps to the one the spec names.
    let commands: Vec<Option<Command>> = layer
        .tray_menu()
        .into_iter()
        .filter_map(|item| match item {
            TrayMenuItem::Action { action, .. } => Some(action.command()),
            _ => None,
        })
        .collect();
    assert_eq!(
        commands,
        vec![None, Some(Command::PlayPause), Some(Command::Previous), Some(Command::Next), None]
    );
    // `ShowHideWindow` and `Quit` are the front end's business, not the player's.
    assert_eq!(TrayAction::ShowHideWindow.command(), None);
    assert_eq!(TrayAction::Quit.command(), None);
}

#[test]
fn the_tray_show_hide_and_quit_entries_are_not_player_commands() {
    // F324: "Show/Hide Window" closes an open Miniplayer first, otherwise hides a visible
    // main window, otherwise shows and focuses it. That decision needs three facts the OS
    // layer does not have (is there a miniplayer, is the main window visible), so the model
    // deliberately answers `None` and the request reaches the front end as a
    // `TrayAction::ShowHideWindow` — it must never be turned into a player command.
    let layer = OsLayer::new(OsLayerConfig::default());
    let actions: Vec<TrayAction> = layer
        .tray_menu()
        .into_iter()
        .filter_map(|item| match item {
            TrayMenuItem::Action { action, .. } => Some(action),
            _ => None,
        })
        .collect();
    assert_eq!(
        actions,
        vec![
            TrayAction::ShowHideWindow,
            TrayAction::PlayPause,
            TrayAction::Previous,
            TrayAction::Next,
            TrayAction::Quit,
        ]
    );
    assert_eq!(TrayAction::ShowHideWindow.command(), None);
    assert_eq!(TrayAction::Quit.command(), None);
    // The three transport entries do map, and to the commands the spec names.
    assert_eq!(TrayAction::PlayPause.command(), Some(Command::PlayPause));
    assert_eq!(TrayAction::Previous.command(), Some(Command::Previous));
    assert_eq!(TrayAction::Next.command(), Some(Command::Next));
    // The heading is a heading, not an action: a disabled entry has nothing to click.
    assert!(matches!(layer.tray_menu()[0], TrayMenuItem::Heading("VYRO")));
}

#[test]
fn tray_icon_selection_follows_the_platform_rules() {
    use ytm_os::Platform;
    assert_eq!(TrayIcon::for_platform(Platform::Windows, 0, true), TrayIcon::WindowsIco);
    assert_eq!(TrayIcon::for_platform(Platform::MacOs, 1, false), TrayIcon::MacTemplate);
    assert_eq!(TrayIcon::for_platform(Platform::Linux, 1, false), TrayIcon::White);
    assert_eq!(TrayIcon::for_platform(Platform::Linux, 2, true), TrayIcon::Black);
    assert_eq!(TrayIcon::for_platform(Platform::Linux, 0, true), TrayIcon::White);
    assert_eq!(TrayIcon::for_platform(Platform::Linux, 0, false), TrayIcon::Black);
    for icon in [TrayIcon::WindowsIco, TrayIcon::MacTemplate, TrayIcon::White, TrayIcon::Black] {
        assert!(icon.file_name().ends_with(".png") || icon.file_name().ends_with(".ico"));
    }
}

#[test]
fn media_controls_translate_to_the_originals_commands() {
    let state = playing_state();
    let cases = [
        (MediaControl::PlayPause, Command::PlayPause),
        (MediaControl::Play, Command::Play),
        (MediaControl::Pause, Command::Pause),
        (MediaControl::Stop, Command::Pause),
        (MediaControl::Next, Command::Next),
        (MediaControl::Previous, Command::Previous),
        (MediaControl::ToggleShuffle, Command::Shuffle),
        (MediaControl::SetLoop(RepeatMode::All), Command::RepeatMode(RepeatMode::All)),
    ];
    for (control, command) in cases {
        assert_eq!(control.to_command(&state), Some(command), "{control:?}");
    }
    // Bounded absolute seek, clamped relative seek, and the past-the-end → next rule.
    assert_eq!(MediaControl::SeekTo(10.0).to_command(&state), Some(Command::SeekTo(10.0)));
    assert_eq!(MediaControl::SeekTo(500.0).to_command(&state), None);
    assert_eq!(MediaControl::SeekTo(-1.0).to_command(&state), None);
    assert_eq!(MediaControl::SeekBy(-1_000.0).to_command(&state), Some(Command::SeekTo(0.0)));
    assert_eq!(MediaControl::SeekBy(1_000.0).to_command(&state), Some(Command::Next));
    assert_eq!(MediaControl::SetVolume(0.5).to_command(&state), Some(Command::SetVolume(50)));
    // Without a track, seeking is dropped rather than sent to a player that has nothing to
    // seek in.
    assert_eq!(MediaControl::SeekTo(1.0).to_command(&PlayerState::default()), None);
    assert_eq!(
        MediaControl::SeekTo(1.0).to_commands(&PlayerState::default()),
        MediaOutcome::Ignored("no track loaded")
    );
}

#[test]
fn the_external_link_allow_list_refuses_anything_else() {
    // Allowed: the four Google-owned domains the YTM view may open.
    for allowed in [
        "https://music.youtube.com/watch?v=x",
        "https://accounts.google.com/ServiceLogin",
        "https://yt3.ggpht.com/a",
        "https://lh3.googleusercontent.com/b",
    ] {
        assert!(ExternalLinkPolicy::MusicView.allows(allowed), "{allowed}");
    }
    // Everything else is refused, with a reason.
    for denied in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,x",
        "vbscript:msgbox(1)",
        "smb://server/share",
        "ftp://youtube.com/",
        "ytmd://play/abc",
        "chrome://settings",
        "https://attacker.test/",
        "https://youtube.com.attacker.test/",
    ] {
        assert!(!ExternalLinkPolicy::MusicView.allows(denied), "{denied}");
        match ExternalLinkPolicy::MusicView.verdict(denied) {
            ExternalLinkVerdict::Deny(_) => {}
            ExternalLinkVerdict::Open => panic!("{denied} must be denied"),
        }
    }
    // The settings window links to no website.
    assert!(!ExternalLinkPolicy::Settings.allows("https://github.com/"));
    assert!(!ExternalLinkPolicy::DenyAll.allows("https://youtube.com/"));

    // Opening something the policy refuses is an error, and nothing is launched.
    let error =
        ytm_os::external::open_external("file:///etc/passwd", ExternalLinkPolicy::MusicView)
            .expect_err("file: must not be opened");
    assert!(matches!(error, ytm_core::CoreError::InvalidArgument(_)));
}

#[test]
fn a_second_launch_request_carries_the_parsed_link() {
    let launch = ytm_os::Launch::from_args(["vyro", "--flag", "ytmd://play/abc/PL1", "/tmp/x"]);
    assert_eq!(launch.deep_link.as_deref(), Some("ytmd://play/abc/PL1"));
    assert_eq!(launch.args.len(), 4);
    assert_eq!(launch.requests().len(), 1);
    let invalid = ytm_os::Launch::from_args(["vyro", "ytmd://play/"]);
    assert!(matches!(invalid.requests()[0], OsRequest::DeepLinkRejected(_)));
    assert!(ytm_os::Launch::from_args(["vyro"]).requests().is_empty());
}

#[test]
fn platform_capabilities_are_the_originals() {
    use ytm_os::Platform;
    assert!(Platform::Windows.has_taskbar_controls());
    assert!(!Platform::MacOs.has_taskbar_controls());
    assert!(!Platform::Linux.has_taskbar_controls());
    assert!(Platform::Windows.supports_auto_update());
    assert!(!Platform::MacOs.supports_auto_update());
    assert!(Platform::Linux.supports_enhanced_media());
    assert!(!Platform::MacOs.supports_enhanced_media());
    assert!(Platform::MacOs.has_app_menu());
    assert!(Platform::Windows.shows_hide_to_tray());
    assert!(!Platform::MacOs.shows_hide_to_tray());
}

#[test]
fn a_stopped_player_pushes_no_metadata_and_a_stopped_taskbar() {
    let layer = OsLayer::new(OsLayerConfig::default());
    // Before any state is pushed, everything is "nothing playing".
    assert!(layer.media_snapshot().is_stopped());
    assert_eq!(layer.taskbar_progress().fraction(), None);
    let buttons = layer.taskbar_buttons();
    assert_eq!(buttons.len(), 3);
    assert!(buttons.iter().all(|button| button.disabled));
}

#[test]
fn the_shortcut_backend_explains_itself_on_wayland() {
    let layer = OsLayer::new(OsLayerConfig::default());
    let backend = layer.shortcut_backend();
    if backend.available {
        assert!(backend.note.is_empty());
    } else {
        // The note must tell the user what to do instead, not just refuse.
        assert!(!backend.note.is_empty());
    }
    assert!(layer.shortcut_failures().is_empty());
}

fn playing_state() -> PlayerState {
    let mut track = Track::placeholder("vidTEST");
    track.title = "Test Song".into();
    track.author = "Test Artist".into();
    track.duration_seconds = 200;
    track.metadata_filled = true;
    PlayerState {
        track_state: VideoState::Playing,
        video_progress: 42.5,
        volume: 55,
        track: Some(track),
        ..PlayerState::default()
    }
}
