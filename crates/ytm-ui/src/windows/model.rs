//! View models and coverage metadata for the settings, dialogs and auxiliary windows.
//!
//! These types deliberately contain plain data only. The UI never reads
//! `SettingsStore`, the companion server, Discord, the updater or the OS layer
//! directly: the app converts service state into these view models and applies the
//! emitted action enums.

/// Which platform the settings window should behave as (tests and screenshots pass an
/// explicit value; the real app uses [`UiPlatform::current`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiPlatform {
    /// Windows.
    Windows,
    /// macOS.
    MacOs,
    /// Linux (X11 or Wayland).
    Linux,
    /// Anything else.
    Other,
}

impl UiPlatform {
    /// The platform this binary was compiled for.
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            Self::Other
        }
    }

    /// `true` on macOS.
    pub const fn is_macos(self) -> bool {
        matches!(self, Self::MacOs)
    }

    /// `true` on Linux.
    pub const fn is_linux(self) -> bool {
        matches!(self, Self::Linux)
    }

    /// `true` on Windows.
    pub const fn is_windows(self) -> bool {
        matches!(self, Self::Windows)
    }

    /// Whether the "hide to tray on close" row is shown (hidden on macOS, F391).
    pub const fn shows_hide_to_tray(self) -> bool {
        !self.is_macos()
    }

    /// Whether the "tray icon style" row is shown (Linux only, F392).
    pub const fn shows_tray_style(self) -> bool {
        self.is_linux()
    }

    /// Whether the enhanced media service row is disabled with a platform message
    /// (macOS, F393).
    pub const fn supports_enhanced_media(self) -> bool {
        !self.is_macos()
    }

    /// Whether taskbar progress is meaningful on this platform.
    pub const fn has_taskbar_controls(self) -> bool {
        self.is_windows()
    }
}

/// One of the ten global shortcut slots, in the original settings order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutSlot {
    /// `shortcuts.playPause`.
    PlayPause,
    /// `shortcuts.next`.
    Next,
    /// `shortcuts.previous`.
    Previous,
    /// `shortcuts.thumbsUp`.
    ThumbsUp,
    /// `shortcuts.thumbsDown`.
    ThumbsDown,
    /// `shortcuts.volumeUp`.
    VolumeUp,
    /// `shortcuts.volumeDown`.
    VolumeDown,
    /// `shortcuts.volumeMute`.
    VolumeMute,
    /// `shortcuts.toggleShuffle`.
    ToggleShuffle,
    /// `shortcuts.toggleRepeat`.
    ToggleRepeat,
}

/// All ten slots in display order.
pub const ALL_SHORTCUT_SLOTS: [ShortcutSlot; 10] = [
    ShortcutSlot::PlayPause,
    ShortcutSlot::Next,
    ShortcutSlot::Previous,
    ShortcutSlot::ThumbsUp,
    ShortcutSlot::ThumbsDown,
    ShortcutSlot::VolumeUp,
    ShortcutSlot::VolumeDown,
    ShortcutSlot::VolumeMute,
    ShortcutSlot::ToggleShuffle,
    ShortcutSlot::ToggleRepeat,
];

impl ShortcutSlot {
    /// Position in [`ALL_SHORTCUT_SLOTS`].
    pub const fn index(self) -> usize {
        match self {
            Self::PlayPause => 0,
            Self::Next => 1,
            Self::Previous => 2,
            Self::ThumbsUp => 3,
            Self::ThumbsDown => 4,
            Self::VolumeUp => 5,
            Self::VolumeDown => 6,
            Self::VolumeMute => 7,
            Self::ToggleShuffle => 8,
            Self::ToggleRepeat => 9,
        }
    }

    /// The verbatim label from the original settings window.
    pub const fn label(self) -> &'static str {
        match self {
            Self::PlayPause => "Play/Pause",
            Self::Next => "Next",
            Self::Previous => "Previous",
            Self::ThumbsUp => "Thumbs Up",
            Self::ThumbsDown => "Thumbs Down",
            Self::VolumeUp => "Increase Volume",
            Self::VolumeDown => "Decrease Volume",
            Self::VolumeMute => "Mute Volume",
            Self::ToggleShuffle => "Toggle Shuffle",
            Self::ToggleRepeat => "Toggle Repeat",
        }
    }

    /// The `config.json` key (`shortcuts.*`).
    pub const fn store_key(self) -> &'static str {
        match self {
            Self::PlayPause => "shortcuts.playPause",
            Self::Next => "shortcuts.next",
            Self::Previous => "shortcuts.previous",
            Self::ThumbsUp => "shortcuts.thumbsUp",
            Self::ThumbsDown => "shortcuts.thumbsDown",
            Self::VolumeUp => "shortcuts.volumeUp",
            Self::VolumeDown => "shortcuts.volumeDown",
            Self::VolumeMute => "shortcuts.volumeMute",
            Self::ToggleShuffle => "shortcuts.toggleShuffle",
            Self::ToggleRepeat => "shortcuts.toggleRepeat",
        }
    }

    /// The remote command the bound shortcut sends (spec §22).
    pub const fn remote_command(self) -> &'static str {
        match self {
            Self::PlayPause => "playPause",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::ThumbsUp => "toggleLike",
            Self::ThumbsDown => "toggleDislike",
            Self::VolumeUp => "volumeUp",
            Self::VolumeDown => "volumeDown",
            Self::VolumeMute => "toggleMute",
            Self::ToggleShuffle => "shuffle",
            Self::ToggleRepeat => "cycleRepeatMode",
        }
    }
}

/// Why a shortcut binding is not in effect, mirroring `ytm_os::ShortcutFailure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutFailureKind {
    /// The stored accelerator could not be parsed.
    Invalid,
    /// The accelerator has no key code on this platform.
    Unmappable,
    /// Another application already owns the combination.
    Taken,
    /// Global shortcuts cannot be registered in this session (Wayland/headless).
    Unsupported,
}

/// One shortcut failure row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutFailureView {
    /// Failure class (also picks the icon/tooltip wording).
    pub kind: ShortcutFailureKind,
    /// Human-readable detail (from the OS layer or the recorder).
    pub message: String,
}

/// mDNS state inside a running companion server (`ytm_companion::MdnsStatus`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MdnsUiStatus {
    /// Advertising turned off.
    #[default]
    Disabled,
    /// Advertising is running.
    Running,
    /// Multicast bind failed; HTTP/IPC still run.
    Failed {
        /// Why discovery is unavailable.
        error: String,
    },
}

/// Companion server status (`ytm_companion::CompanionStatus`) as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CompanionUiStatus {
    /// Server is off.
    #[default]
    Disabled,
    /// Startup is in progress on the companion runtime thread.
    Starting,
    /// HTTP/IPC are serving.
    Running {
        /// HTTP bind address, e.g. `0.0.0.0:9863`.
        http_addr: String,
        /// mDNS discovery state.
        mdns: MdnsUiStatus,
    },
    /// Startup failed; nothing is left listening.
    Failed {
        /// Human-readable failure reason.
        error: String,
    },
}

/// One authorized companion entry shown in the settings table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionTokenView {
    /// Client application id (shown as the secondary line and used to revoke).
    pub app_id: String,
    /// Client application name (untrusted text: display after [`sanitize_app_name`]).
    pub app_name: String,
    /// Client application version.
    pub app_version: String,
}

/// Update state shown in the About tab and the updater window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateViewState {
    /// Nothing has happened yet.
    #[default]
    Idle,
    /// A check is running.
    Checking,
    /// An update was found and is downloading.
    Available,
    /// No update is available.
    NotAvailable,
    /// An update is staged and waiting for a restart.
    Downloaded,
    /// The last check or download failed.
    Error,
}

/// Build/version information shown in the About tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AboutInfo {
    /// App version string.
    pub version: String,
    /// Git branch, or `None`.
    pub branch: Option<String>,
    /// Git commit hash, shown truncated to seven characters, or `None`.
    pub commit: Option<String>,
    /// Platform name shown in the version block.
    pub platform: String,
    /// UI renderer description.
    pub renderer: String,
    /// Build variant label.
    pub variant: String,
}

impl Default for AboutInfo {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            branch: option_env!("YTMD_GIT_BRANCH").map(str::to_string),
            commit: option_env!("YTMD_GIT_COMMIT_HASH").map(str::to_string),
            platform: std::env::consts::OS.into(),
            renderer: "Native".into(),
            variant: option_env!("YTMD_BUILD_VARIANT").unwrap_or("Standard build").to_string(),
        }
    }
}

/// The complete settings window view model.
///
/// Field defaults match `ytm_store::schema::defaults` for every user-facing key
/// (verified by a test); the runtime-status fields start in their safe defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsView {
    /// Platform rules for conditional rows.
    pub platform: UiPlatform,
    /// Whether OS-backed secret storage is available.
    pub safe_storage_available: bool,

    /// When `Some`, the control is disabled and this plain sentence explains why.
    /// `None` (the default) leaves the control enabled; the app supplies the
    /// availability of features implemented outside the UI crate.
    pub hide_to_tray_on_close_disabled_reason: Option<String>,
    /// See [`Self::hide_to_tray_on_close_disabled_reason`].
    pub continue_where_left_off_paused_disabled_reason: Option<String>,

    /// `general.hideToTrayOnClose`.
    pub hide_to_tray_on_close: bool,
    /// `general.showNotificationOnSongChange`.
    pub show_notification_on_song_change: bool,
    /// When `Some`, desktop notifications cannot be shown on this installation and this
    /// sentence explains why (for example a portable Windows copy without the Start-menu
    /// shortcut carrying the app identity).
    pub notification_unavailable_reason: Option<String>,
    /// `general.startOnBoot`.
    pub start_on_boot: bool,
    /// `general.graphics`: `automatic`, `composition`, `classic` or
    /// `compatibility`.
    pub graphics: String,

    /// `appearance.trayIconStyle` (0 Auto, 1 White, 2 Black; Linux only).
    pub tray_icon_style: i64,

    /// `playback.continueWhereYouLeftOff`.
    pub continue_where_left_off: bool,
    /// `playback.lowPowerAnimation`.
    pub low_power_animation: bool,
    /// `playback.continueWhereYouLeftOffPaused`.
    pub continue_where_left_off_paused: bool,
    /// `playback.progressInTaskbar` (Windows only).
    pub progress_in_taskbar: bool,
    /// `playback.reportHistory`.
    pub report_history: bool,
    /// Settings > Playback > Audio quality.
    pub audio: super::AudioQualityView,
    /// Whether an in-memory account session is currently available.
    pub signed_in: bool,
    /// `playback.autoplayRecommendations`.
    pub autoplay_recommendations: bool,
    /// `recommendations.enabled`.
    pub recommendations_enabled: bool,
    /// Whether the persistent native STOP marker is active.
    pub native_stop_active: bool,
    /// Reason stored in the STOP marker.
    pub native_stop_reason: Option<String>,

    /// `integrations.companionServerEnabled`.
    pub companion_server_enabled: bool,
    /// `integrations.companionServerCORSWildcardEnabled`.
    pub companion_server_cors_wildcard_enabled: bool,
    /// `integrations.discordPresenceEnabled`.
    pub discord_presence_enabled: bool,
    /// `integrations.enhancedMediaServiceEnabled` (restart required, beta).
    pub enhanced_media_service_enabled: bool,

    /// `shortcuts.*` accelerators, indexed by [`ShortcutSlot::index`].
    pub shortcuts: [String; 10],
    /// Per-slot registration failures, indexed by [`ShortcutSlot::index`].
    pub shortcut_failures: [Option<ShortcutFailureView>; 10],
    /// Backend note (Wayland/headless unsupported sentence).
    pub shortcut_backend_note: Option<String>,

    /// Companion server live status.
    pub companion_status: CompanionUiStatus,
    /// Authorization window armed flag (memory store, five-minute auto-disable).
    pub companion_auth_window_enabled: bool,
    /// Authorized companions (secret token list without token hashes).
    pub companion_tokens: Vec<CompanionTokenView>,
    /// Whether Discord gave up after 30 connection attempts.
    pub discord_connection_failed: bool,

    /// Updater state; disabled when `update_disabled_reason` is `Some`.
    pub update_state: UpdateViewState,
    /// Why updates are unavailable (`updates not configured`, platform message, …).
    pub update_disabled_reason: Option<String>,
    /// Whether updates come from the public GitHub repository `uintptr64/VYRO`.
    pub update_source_github: bool,
    /// Safe message from the last failed update check/download.
    pub update_error: Option<String>,
    /// Version offered or staged by the updater, when known.
    pub update_available_version: Option<String>,
    /// Release notes for the offered/staged update, when known.
    pub update_release_notes: Option<String>,
    /// About-tab build info.
    pub about: AboutInfo,
}

impl Default for SettingsView {
    fn default() -> Self {
        Self {
            platform: UiPlatform::current(),
            safe_storage_available: true,
            hide_to_tray_on_close_disabled_reason: None,
            continue_where_left_off_paused_disabled_reason: None,
            hide_to_tray_on_close: false,
            show_notification_on_song_change: false,
            notification_unavailable_reason: None,
            start_on_boot: false,
            graphics: "automatic".to_owned(),
            tray_icon_style: 0,
            continue_where_left_off: true,
            low_power_animation: true,
            continue_where_left_off_paused: true,
            progress_in_taskbar: false,
            report_history: true,
            audio: Default::default(),
            signed_in: false,
            autoplay_recommendations: true,
            recommendations_enabled: true,
            native_stop_active: false,
            native_stop_reason: None,
            companion_server_enabled: false,
            companion_server_cors_wildcard_enabled: true,
            discord_presence_enabled: false,
            enhanced_media_service_enabled: true,
            shortcuts: std::array::from_fn(|_| String::new()),
            shortcut_failures: std::array::from_fn(|_| None),
            shortcut_backend_note: None,
            companion_status: CompanionUiStatus::Disabled,
            companion_auth_window_enabled: false,
            companion_tokens: Vec::new(),
            discord_connection_failed: false,
            update_state: UpdateViewState::Idle,
            update_disabled_reason: Some("updates not configured".into()),
            update_source_github: false,
            update_error: None,
            update_available_version: None,
            update_release_notes: None,
            about: AboutInfo::default(),
        }
    }
}

/// What one `config.json` key maps to in the UI: a control or an explicit reason it is
/// intentionally not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsKeyCoverage {
    /// Rendered by the settings window in `section` with `label`.
    Shown {
        /// Settings sidebar tab.
        section: &'static str,
        /// Verbatim label or control description.
        label: &'static str,
    },
    /// Deliberately not shown, with a user/developer-facing reason.
    Hidden {
        /// Why the key has no control.
        reason: &'static str,
    },
}

/// The settings key of the partial redraw of moving bars (Playback tab).
pub const KEY_LOW_POWER_ANIMATION: &str = "playback.lowPowerAnimation";
/// The settings key whose control is on the General tab.
pub const KEY_DISABLE_HW_ACCEL: &str = "general.disableHardwareAcceleration";
/// The settings key whose control is on the General tab.
pub const KEY_HIDE_TO_TRAY: &str = "general.hideToTrayOnClose";
/// The settings key whose control is on the General tab.
pub const KEY_NOTIFY_SONG_CHANGE: &str = "general.showNotificationOnSongChange";
/// The settings key whose control is on the General tab.
pub const KEY_START_ON_BOOT: &str = "general.startOnBoot";
/// The settings key whose control is on the General tab (Linux only).
pub const KEY_TRAY_ICON_STYLE: &str = "appearance.trayIconStyle";
/// The settings key whose control is on the Playback tab.
pub const KEY_CONTINUE: &str = "playback.continueWhereYouLeftOff";
/// The settings key whose control is on the Playback tab.
pub const KEY_CONTINUE_PAUSED: &str = "playback.continueWhereYouLeftOffPaused";
/// The settings key whose control is on the Playback tab.
pub const KEY_SPEAKER_FILL: &str = "playback.enableSpeakerFill";
/// The settings key whose control is on the Playback tab.
pub const KEY_PROGRESS_IN_TASKBAR: &str = "playback.progressInTaskbar";
/// The settings key whose control is on the Playback tab.
pub const KEY_RATIO_VOLUME: &str = "playback.ratioVolume";
/// The settings key whose control is on the Playback tab.
pub const KEY_REPORT_HISTORY: &str = "playback.reportHistory";
/// The old engine choice (ignored).
pub const KEY_PLAYBACK_ENGINE: &str = "playback.engine";
/// Stored by older versions; read by nothing.
pub const KEY_PLAYBACK_ENGINE_WARNING: &str = "playback.engineWarningAccepted";
/// The settings key whose control is on the Integrations tab.
pub const KEY_COMPANION_ENABLED: &str = "integrations.companionServerEnabled";
/// The settings key whose authorized-companion table is on the Integrations tab.
pub const KEY_COMPANION_TOKENS: &str = "integrations.companionServerAuthTokens";
/// The settings key whose control is on the Integrations tab.
pub const KEY_COMPANION_CORS: &str = "integrations.companionServerCORSWildcardEnabled";
/// The settings key whose control is on the Integrations tab.
pub const KEY_DISCORD: &str = "integrations.discordPresenceEnabled";
/// The settings key whose control is on the Integrations tab.
pub const KEY_ENHANCED_MEDIA: &str = "integrations.enhancedMediaServiceEnabled";

/// Maps a `config.json` key to the control that shows it, or the documented reason it
/// is intentionally hidden.
///
/// Returns `None` only for a key that is not in `ytm-store`'s schema; the test
/// `every_store_key_is_shown_or_documented_hidden` iterates the real schema and asserts
/// every key maps to `Some`.
pub fn settings_key_coverage(key: &str) -> Option<SettingsKeyCoverage> {
    use SettingsKeyCoverage::{Hidden, Shown};
    Some(match key {
        "playback.premiumWarningAccepted" => {
            Hidden { reason: "Set by accepting the warning on the Premium switch" }
        }
        "playback.preferAlbumVersions" => {
            Shown { section: "Playback", label: "Prefer album versions" }
        }
        "metadata.version" => Hidden {
            reason: "Internal schema version; the original never edited it in the UI (F063)",
        },
        "metadata.appVersion" => Hidden {
            reason: "Changelog acknowledgement marker written when the changelog closes (F064)",
        },
        KEY_DISABLE_HW_ACCEL | KEY_SPEAKER_FILL => {
            Hidden { reason: "Only changed the removed web player; kept in config.json (no UI)" }
        }
        KEY_HIDE_TO_TRAY => {
            Shown { section: "General", label: "Hide to tray on close (hidden on macOS, F391)" }
        }
        KEY_NOTIFY_SONG_CHANGE => {
            Shown { section: "General", label: "Tell me when the next song starts" }
        }
        KEY_START_ON_BOOT => Shown { section: "General", label: "Open VYRO at sign-in" },
        "general.graphics" => Shown { section: "General", label: "Graphics mode (Windows only)" },
        "general.startMinimized" => Hidden {
            reason: "Dead setting in the original; kept in config.json for round-trip only, no UI or behaviour (D-007)",
        },
        "appearance.alwaysShowVolumeSlider"
        | "appearance.customCSSEnabled"
        | "appearance.customCSSPath"
        | "appearance.zoom" => Hidden {
            reason: "Only changed how the removed Classic view looked; kept in config.json (no UI)",
        },
        KEY_TRAY_ICON_STYLE => {
            Shown { section: "General", label: "Tray icon style (Linux only, F392)" }
        }
        "appearance.themeMode" => {
            Hidden { reason: "The app has one dark theme; a stored value is kept and ignored" }
        }
        "appearance.accentColor" => {
            Hidden { reason: "The app has one accent colour; a stored value is kept and ignored" }
        }
        "appearance.sidebarWidth"
        | "appearance.sidebarView"
        | "appearance.sidebarCollapsed"
        | "appearance.sidebarListDefault" => {
            Hidden { reason: "Changed by the sidebar itself in the main window" }
        }
        KEY_CONTINUE => Shown { section: "Playback", label: "Bring back my last song" },
        KEY_CONTINUE_PAUSED => Shown { section: "Playback", label: "Start it paused" },
        KEY_PROGRESS_IN_TASKBAR => {
            Shown { section: "Playback", label: "Show track progress on taskbar (Windows only)" }
        }
        KEY_RATIO_VOLUME => {
            Hidden { reason: "No setting any more; read once to convert the saved volume" }
        }
        KEY_LOW_POWER_ANIMATION => Shown { section: "Playback", label: "Low-power animation" },
        KEY_REPORT_HISTORY => {
            Shown { section: "Playback", label: "Add plays to my YouTube history" }
        }
        KEY_PLAYBACK_ENGINE => {
            Hidden { reason: "There is one playback engine; a stored value is kept and ignored" }
        }
        KEY_PLAYBACK_ENGINE_WARNING => {
            Hidden { reason: "Written when the notice before the first playback is accepted" }
        }
        "playback.audioQuality" => Shown { section: "Playback", label: "Audio quality" },
        "playback.audioFormat" => Shown { section: "Playback", label: "Audio format" },
        "playback.premiumQuality" => Shown { section: "Playback", label: "Premium quality" },
        "playback.transition" => Shown { section: "Playback", label: "Song transitions" },
        "playback.crossfadeSeconds" => {
            Shown { section: "Playback", label: "Fade length (Smart and Crossfade)" }
        }
        "playback.speed" => Shown { section: "Playback", label: "Playback speed" },
        "playback.loudnessNormalization" => {
            Shown { section: "Playback", label: "Loudness normalization" }
        }
        "playback.loudnessTargetLufs" => Shown { section: "Playback", label: "Loudness target" },
        "playback.autoplayRecommendations" => {
            Shown { section: "Playback", label: "Fill the queue with recommendations" }
        }
        "recommendations.enabled" => {
            Shown { section: "Playback", label: "Learn from what you play" }
        }
        KEY_COMPANION_ENABLED => Shown {
            section: "Integrations",
            label: "Companion server (with live status and LAN warning)",
        },
        KEY_COMPANION_TOKENS => Shown {
            section: "Integrations",
            label: "Authorized companions table with revoke buttons (secret list)",
        },
        KEY_COMPANION_CORS => Shown { section: "Integrations", label: "Let web pages reach it" },
        KEY_DISCORD => Shown { section: "Integrations", label: "Show my song on Discord" },
        KEY_ENHANCED_MEDIA => Shown {
            section: "Integrations",
            label: "Enhanced media service (beta, restart required)",
        },
        "shortcuts.playPause" => Shown { section: "Shortcuts", label: "Play/Pause" },
        "shortcuts.next" => Shown { section: "Shortcuts", label: "Next" },
        "shortcuts.previous" => Shown { section: "Shortcuts", label: "Previous" },
        "shortcuts.thumbsUp" => Shown { section: "Shortcuts", label: "Thumbs Up" },
        "shortcuts.thumbsDown" => Shown { section: "Shortcuts", label: "Thumbs Down" },
        "shortcuts.volumeUp" => Shown { section: "Shortcuts", label: "Increase Volume" },
        "shortcuts.volumeDown" => Shown { section: "Shortcuts", label: "Decrease Volume" },
        "shortcuts.volumeMute" => Shown { section: "Shortcuts", label: "Mute Volume" },
        "shortcuts.toggleShuffle" => Shown { section: "Shortcuts", label: "Toggle Shuffle" },
        "shortcuts.toggleRepeat" => Shown { section: "Shortcuts", label: "Toggle Repeat" },
        "state.lastUrl" => {
            Hidden { reason: "Runtime resume state written by the player/view manager (F096)" }
        }
        "state.lastPlaylistId" => {
            Hidden { reason: "Runtime resume state written by the player/view manager (F097)" }
        }
        "state.lastVideoId" => {
            Hidden { reason: "Runtime resume state written by the player/view manager (F098)" }
        }
        "state.windowBounds" => {
            Hidden { reason: "Window geometry persisted by the window manager (F099)" }
        }
        "state.windowMaximized" => {
            Hidden { reason: "Window geometry persisted by the window manager (F100)" }
        }
        "state.miniplayerWindowBounds" => {
            Hidden { reason: "Miniplayer geometry persisted by the window manager (F101)" }
        }
        "developer.enableDevTools" => Hidden {
            reason: "Not exposed by the original settings UI; the player window is never shown, so there is nothing to inspect (F104)",
        },
        _ => return None,
    })
}

/// How many schema keys the settings coverage table handles (the `ytm-store` schema).
pub const SETTINGS_KEY_COUNT: usize = 62;

/// Sanitizes an untrusted companion application name for display in the authorize
/// window.
///
/// Strips control characters and Unicode direction-override / bidi formatting
/// characters, collapses whitespace, limits the result to 48 UTF-16 units (on a scalar
/// boundary), and substitutes `"Unknown application"` if nothing remains.
pub fn sanitize_app_name(raw: &str) -> String {
    let mut cleaned = String::new();
    for ch in raw.chars() {
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') {
                cleaned.push(' ');
            }
            continue;
        }
        if is_bidi_or_format(ch) {
            continue;
        }
        cleaned.push(ch);
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let total_utf16: usize = collapsed.chars().map(char::len_utf16).sum();
    if total_utf16 <= 48 {
        return if collapsed.is_empty() { "Unknown application".into() } else { collapsed };
    }
    // Reserve one unit for the ellipsis so long names end on a word boundary when
    // possible instead of cutting a word in half.
    let mut limited = String::new();
    let mut utf16 = 0usize;
    for ch in collapsed.chars() {
        let len = ch.len_utf16();
        if utf16 + len > 47 {
            break;
        }
        limited.push(ch);
        utf16 += len;
    }
    if let Some(space) = limited.rfind(' ') {
        let prefix_len = limited[..space].chars().count();
        if prefix_len >= 12 {
            limited.truncate(space);
        }
    }
    limited = limited.trim_end().to_string();
    limited.push('…');
    if limited.chars().all(|c| c == '…') { "Unknown application".into() } else { limited }
}

fn is_bidi_or_format(ch: char) -> bool {
    matches!(
        ch as u32,
        0x061C
            | 0x200B
            | 0x200E..=0x200F
            | 0x202A..=0x202E
            | 0x2066..=0x2069
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x1D173..=0x1D17A
    )
}

/// One pending companion authorization request as displayed by the authorize window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizeRequestView {
    /// Correlation id from the companion server (never displayed as trusted text).
    pub request_id: String,
    /// Raw client application name (sanitized with [`sanitize_app_name`] before
    /// display).
    pub app_name: String,
    /// Four-digit code the user compares with the client.
    pub code: String,
    /// Seconds until the request times out and becomes a denial, when known.
    pub seconds_remaining: Option<u32>,
}

impl AuthorizeRequestView {
    /// The sanitized application name to paint.
    pub fn display_name(&self) -> String {
        sanitize_app_name(&self.app_name)
    }
}

/// One parsed markdown block for the changelog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangelogBlock {
    /// `# heading`.
    Heading(String),
    /// `## subheading`.
    Subheading(String),
    /// Bullet list item.
    Bullet(String),
    /// Paragraph text (inline markup kept for the renderer).
    Paragraph(String),
    /// `---` divider.
    Divider,
    /// Fenced code block.
    Code(String),
}

/// The changelog window view model (`Changelog` release metadata).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChangelogView {
    /// Version/name shown under the heading (e.g. `v2.1.0`).
    pub version: String,
    /// Raw markdown release notes (rendered by the window; links emit OpenUrl).
    pub notes: String,
}

/// Maximum bytes of release-note markdown rendered by the changelog window.
pub const MAX_CHANGELOG_NOTES_BYTES: usize = 256 * 1024;
/// Maximum number of blocks rendered from untrusted release notes.
pub const MAX_CHANGELOG_BLOCKS: usize = 2000;

/// A compact markdown block parser for release notes and changelog content.
///
/// Supports headings, bullets, fenced code blocks, horizontal rules and paragraphs;
/// inline `**bold**`, `` `code` `` and `[text](url)` / bare URLs are rendered by the
/// window's inline renderer.
pub fn parse_changelog_markdown(notes: &str) -> Vec<ChangelogBlock> {
    let notes = if notes.len() > MAX_CHANGELOG_NOTES_BYTES {
        let mut end = MAX_CHANGELOG_NOTES_BYTES;
        while !notes.is_char_boundary(end) {
            end -= 1;
        }
        &notes[..end]
    } else {
        notes
    };
    let mut blocks = Vec::new();
    let mut paragraph = Vec::new();
    let mut in_code = false;
    let mut code = Vec::new();
    let flush_paragraph = |paragraph: &mut Vec<String>, blocks: &mut Vec<ChangelogBlock>| {
        if !paragraph.is_empty() {
            blocks.push(ChangelogBlock::Paragraph(paragraph.join(" ")));
            paragraph.clear();
        }
    };
    for line in notes.lines() {
        if blocks.len() >= MAX_CHANGELOG_BLOCKS {
            break;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_code {
                blocks.push(ChangelogBlock::Code(code.join("\n")));
                code.clear();
                in_code = false;
            } else {
                flush_paragraph(&mut paragraph, &mut blocks);
                in_code = true;
            }
            continue;
        }
        if in_code {
            code.push(line.to_string());
            continue;
        }
        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            continue;
        }
        if trimmed == "---" || trimmed == "***" {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(ChangelogBlock::Divider);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(ChangelogBlock::Subheading(rest.to_string()));
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(ChangelogBlock::Subheading(rest.to_string()));
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(ChangelogBlock::Heading(rest.to_string()));
        } else if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* "))
        {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(ChangelogBlock::Bullet(rest.to_string()));
        } else {
            paragraph.push(trimmed.to_string());
        }
    }
    if in_code {
        blocks.push(ChangelogBlock::Code(code.join("\n")));
    }
    flush_paragraph(&mut paragraph, &mut blocks);
    blocks
}

/// The updater splash window content.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateWindowView {
    /// Checking for updates.
    #[default]
    Checking,
    /// No update is available.
    NoUpdates,
    /// Downloading an update.
    Downloading,
    /// Update downloaded, restarting.
    Restarting,
    /// The check failed.
    Error,
    /// Updates cannot run in this build; carries the user-facing reason
    /// (e.g. `updates not configured`).
    NotConfigured(String),
}

impl UpdateWindowView {
    /// The status line shown below the loader.
    pub fn status_text(&self) -> String {
        match self {
            Self::Checking => "Checking for updates…".into(),
            Self::NoUpdates => "No updates available".into(),
            Self::Downloading => "Downloading update…".into(),
            Self::Restarting => "Restarting to finish the update…".into(),
            Self::Error => "Couldn't check for updates".into(),
            Self::NotConfigured(_) => "Updates are not set up for this build.".into(),
        }
    }
}

/// The crash screen content (F342–F344).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashView {
    /// Environment details lines (`version`, `platform`, …).
    pub environment: Vec<String>,
    /// Error name/message/cause summary.
    pub message: String,
    /// Stack trace text (already redacted by the crash handler).
    pub stack: String,
    /// Whether this is a development build (offers Continue actions, F344).
    pub dev_build: bool,
}

impl Default for CrashView {
    fn default() -> Self {
        Self {
            environment: vec!["2.1.0".into(), "Linux".into(), "Native".into()],
            message: "Name: Error\nMessage: Animation frame could not be painted\nCause: Unknown"
                .into(),
            stack: "at crates/ytm-ui/src/shell.rs:1:1\nat crates/ytm-app/src/main.rs:1:1".into(),
            dev_build: false,
        }
    }
}

/// The offline screen content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineView {
    /// Headline (e.g. `You're offline`).
    pub title: String,
    /// Detail line.
    pub message: String,
    /// Whether cached content remains visible underneath/behind the notice.
    pub cached_content_available: bool,
}

impl Default for OfflineView {
    fn default() -> Self {
        Self {
            title: "You're offline".into(),
            message: "Check your internet connection, then try again.".into(),
            cached_content_available: true,
        }
    }
}

/// Stage of the old-app import dialog.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ImportDialogKind {
    /// Ask whether to copy the old settings.
    #[default]
    Ask,
    /// The copy finished.
    Success,
    /// The copy did not finish.
    Failed {
        /// Error detail.
        detail: String,
    },
}

/// The old-app import dialog view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportDialogView {
    /// Current stage.
    pub kind: ImportDialogKind,
    /// Old keys the import would read, for the question text.
    pub preview_keys: Vec<String>,
}

/// Integration failure dialog content (F023).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationErrorView {
    /// Integration display name.
    pub integration: String,
    /// Redacted error detail.
    pub detail: String,
}

impl Default for IntegrationErrorView {
    fn default() -> Self {
        Self {
            integration: "Remote control by other apps".into(),
            detail: "Error: failed to bind 0.0.0.0:9863: Address already in use\n    at crates/ytm-companion/src/server.rs:1:1".into(),
        }
    }
}

/// The miniplayer view model (mirrors the fields of `PlayerState` the miniplayer uses).
#[derive(Debug, Clone, PartialEq)]
pub struct MiniplayerView {
    /// Track title, if a track is loaded.
    pub title: Option<String>,
    /// Track artist/author.
    pub author: Option<String>,
    /// Best thumbnail URL, if any (rendered as generated placeholder art offline).
    pub thumbnail_url: Option<String>,
    /// Stable art seed (video id hash) for offline generated artwork.
    pub art_seed: u64,
    /// Playback state.
    pub track_state: PlaybackStateView,
    /// Duration in seconds.
    pub duration_secs: f64,
    /// Current progress in seconds.
    pub progress_secs: f64,
    /// Volume `0..=100`.
    pub volume: u8,
    /// Muted flag.
    pub muted: bool,
    /// Repeat mode.
    pub repeat_mode: RepeatModeView,
    /// Whether the window is pinned above other windows.
    pub pinned: bool,
    /// Whether the session is Wayland (disables the pin button, F394).
    pub wayland: bool,
}

/// Minimal playback state for the miniplayer (avoids depending on the full backend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackStateView {
    /// Nothing known yet.
    #[default]
    Unknown,
    /// Paused.
    Paused,
    /// Playing.
    Playing,
    /// Buffering.
    Buffering,
}

/// Minimal repeat mode for the miniplayer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatModeView {
    /// Off / unknown.
    #[default]
    None,
    /// Repeat all.
    All,
    /// Repeat one.
    One,
}

impl Default for MiniplayerView {
    fn default() -> Self {
        Self {
            title: Some("Midnight City".into()),
            author: Some("M83".into()),
            thumbnail_url: None,
            art_seed: 0x5eed_1234,
            track_state: PlaybackStateView::Playing,
            duration_secs: 243.0,
            progress_secs: 92.0,
            volume: 70,
            muted: false,
            repeat_mode: RepeatModeView::None,
            pinned: true,
            wayland: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_store_key_is_shown_or_documented_hidden() {
        let keys: Vec<&str> = ytm_store::schema::key_names().collect();
        assert_eq!(keys.len(), SETTINGS_KEY_COUNT);
        let mut shown = 0;
        let mut hidden = 0;
        for key in &keys {
            let coverage = settings_key_coverage(key)
                .unwrap_or_else(|| panic!("schema key {key} is not covered by the settings UI"));
            match coverage {
                SettingsKeyCoverage::Shown { section, label } => {
                    assert!(!section.is_empty(), "{key} has an empty section");
                    assert!(!label.is_empty(), "{key} has an empty label");
                    shown += 1;
                }
                SettingsKeyCoverage::Hidden { reason } => {
                    assert!(reason.len() > 20, "{key} needs a real hidden reason, got {reason:?}");
                    hidden += 1;
                }
            }
        }
        assert_eq!(shown + hidden, keys.len());
        assert_eq!(shown, 36);
        assert_eq!(hidden, 26);
        // No bogus key maps to something.
        assert!(settings_key_coverage("not.a.key").is_none());
    }

    #[test]
    fn default_view_matches_the_schema_defaults() {
        let defaults = ytm_store::schema::defaults("2.1.0");
        let view = SettingsView::default();
        assert_eq!(
            view.hide_to_tray_on_close,
            defaults["general"]["hideToTrayOnClose"].as_bool().unwrap()
        );
        assert_eq!(
            view.show_notification_on_song_change,
            defaults["general"]["showNotificationOnSongChange"].as_bool().unwrap()
        );
        assert_eq!(view.start_on_boot, defaults["general"]["startOnBoot"].as_bool().unwrap());
        assert_eq!(view.tray_icon_style, defaults["appearance"]["trayIconStyle"].as_i64().unwrap());
        assert_eq!(
            view.continue_where_left_off,
            defaults["playback"]["continueWhereYouLeftOff"].as_bool().unwrap()
        );
        assert_eq!(
            view.continue_where_left_off_paused,
            defaults["playback"]["continueWhereYouLeftOffPaused"].as_bool().unwrap()
        );
        assert_eq!(
            view.progress_in_taskbar,
            defaults["playback"]["progressInTaskbar"].as_bool().unwrap()
        );
        assert_eq!(view.report_history, defaults["playback"]["reportHistory"].as_bool().unwrap());
        assert_eq!(f64::from(view.audio.speed), defaults["playback"]["speed"].as_f64().unwrap());
        assert_eq!(
            view.audio.loudness_normalization,
            defaults["playback"]["loudnessNormalization"].as_bool().unwrap()
        );
        assert_eq!(
            view.audio.loudness_target_lufs,
            defaults["playback"]["loudnessTargetLufs"].as_f64().unwrap()
        );
        assert_eq!(
            view.companion_server_enabled,
            defaults["integrations"]["companionServerEnabled"].as_bool().unwrap()
        );
        assert_eq!(
            view.companion_server_cors_wildcard_enabled,
            defaults["integrations"]["companionServerCORSWildcardEnabled"].as_bool().unwrap()
        );
        assert_eq!(
            view.discord_presence_enabled,
            defaults["integrations"]["discordPresenceEnabled"].as_bool().unwrap()
        );
        assert_eq!(
            view.enhanced_media_service_enabled,
            defaults["integrations"]["enhancedMediaServiceEnabled"].as_bool().unwrap()
        );
        for slot in ALL_SHORTCUT_SLOTS {
            assert_eq!(
                view.shortcuts[slot.index()],
                defaults["shortcuts"][slot.store_key().trim_start_matches("shortcuts.")]
                    .as_str()
                    .unwrap()
            );
        }
    }

    #[test]
    fn shortcut_slots_cover_the_schema_keys_in_order() {
        for (i, slot) in ALL_SHORTCUT_SLOTS.iter().enumerate() {
            assert_eq!(slot.index(), i);
            assert!(matches!(
                settings_key_coverage(slot.store_key()),
                Some(SettingsKeyCoverage::Shown { .. })
            ));
            assert!(ytm_store::schema::spec(slot.store_key()).is_some());
        }
    }

    #[test]
    fn app_name_sanitization_strips_controls_and_bidi_overrides() {
        assert_eq!(sanitize_app_name("My Remote"), "My Remote");
        assert_eq!(sanitize_app_name("\u{202E}evil\u{202C} app"), "evil app");
        assert_eq!(sanitize_app_name("line1\nline2\t\u{0007}x"), "line1 line2 x");
        assert_eq!(sanitize_app_name("\u{2066}\u{2069}\u{200F}"), "Unknown application");
        assert_eq!(sanitize_app_name("   "), "Unknown application");
        let long = "é".repeat(60);
        let limited = sanitize_app_name(&long);
        assert!(limited.encode_utf16().count() <= 48);
        assert_eq!(limited.chars().count(), 48);
        assert!(limited.ends_with('…'));
        let emoji = "😀".repeat(30);
        let limited = sanitize_app_name(&emoji);
        assert!(limited.encode_utf16().count() <= 48);
        assert_eq!(limited.chars().count(), 24);
        assert!(limited.ends_with('…'));
        let words = sanitize_app_name("Evil Remote Controller Application With A Long Name");
        assert!(words.ends_with('…'));
        assert!(!words.ends_with(" N…"));
        // Joiners and variation selectors in a legitimate app name survive.
        assert_eq!(
            sanitize_app_name("Family 👨\u{200D}👩\u{200D}👧"),
            "Family 👨\u{200D}👩\u{200D}👧"
        );
        assert_eq!(sanitize_app_name("❤\u{FE0F} Music"), "❤\u{FE0F} Music");
        assert!(words.encode_utf16().count() <= 48);
        assert_eq!(sanitize_app_name("  A   B  "), "A B");
    }

    #[test]
    fn platform_gates_match_the_original_rules() {
        use UiPlatform::{Linux, MacOs, Other, Windows};
        assert!(MacOs.is_macos());
        assert!(!MacOs.shows_hide_to_tray(), "hide-to-tray is hidden on macOS (F391)");
        assert!(!MacOs.supports_enhanced_media(), "enhanced media is disabled on macOS (F393)");
        assert!(!MacOs.shows_tray_style(), "tray style is Linux-only (F392)");

        assert!(Linux.shows_hide_to_tray());
        assert!(Linux.shows_tray_style());
        assert!(Linux.supports_enhanced_media());
        assert!(Linux.is_linux());
        assert!(!Linux.has_taskbar_controls());

        assert!(Windows.shows_hide_to_tray());
        assert!(!Windows.shows_tray_style());
        assert!(Windows.supports_enhanced_media());
        assert!(Windows.has_taskbar_controls());
        assert!(Windows.is_windows());

        assert!(Other.shows_hide_to_tray());
        assert!(!Other.shows_tray_style());
        assert!(Other.supports_enhanced_media());
        assert!(!Other.has_taskbar_controls());
    }

    #[test]
    fn updater_status_strings_match_the_original_states() {
        assert_eq!(UpdateWindowView::Checking.status_text(), "Checking for updates…");
        assert_eq!(UpdateWindowView::NoUpdates.status_text(), "No updates available");
        assert_eq!(UpdateWindowView::Downloading.status_text(), "Downloading update…");
        assert_eq!(UpdateWindowView::Restarting.status_text(), "Restarting to finish the update…");
        assert_eq!(UpdateWindowView::Error.status_text(), "Couldn't check for updates");
        assert_eq!(
            UpdateWindowView::NotConfigured("updates not configured".into()).status_text(),
            "Updates are not set up for this build."
        );
    }

    #[test]
    fn markdown_parser_handles_headings_lists_code_and_paragraphs() {
        let blocks = parse_changelog_markdown(
            "# Title\n\nHello **world**.\n\n- one\n- two\n\n## Fixes\n\n```\ncode\n```\n---\n",
        );
        assert_eq!(
            blocks,
            vec![
                ChangelogBlock::Heading("Title".into()),
                ChangelogBlock::Paragraph("Hello **world**.".into()),
                ChangelogBlock::Bullet("one".into()),
                ChangelogBlock::Bullet("two".into()),
                ChangelogBlock::Subheading("Fixes".into()),
                ChangelogBlock::Code("code".into()),
                ChangelogBlock::Divider,
            ]
        );
    }

    #[test]
    fn realistic_release_notes_are_not_truncated() {
        let notes = format!("# Release\n{}", "- Fixed a realistic release-note item\n".repeat(800));
        assert!(notes.len() < MAX_CHANGELOG_NOTES_BYTES);
        let blocks = parse_changelog_markdown(&notes);
        assert_eq!(blocks.len(), 801);
        assert!(matches!(&blocks[0], ChangelogBlock::Heading(text) if text == "Release"));
        assert!(matches!(&blocks[800], ChangelogBlock::Bullet(text) if text.contains("realistic")));
    }

    #[test]
    fn untrusted_changelog_notes_are_bounded_in_bytes_and_blocks() {
        let huge = format!("# Big\n{}", "- item\n".repeat(100_000));
        let blocks = parse_changelog_markdown(&huge);
        assert!(blocks.len() <= MAX_CHANGELOG_BLOCKS + 1, "{}", blocks.len());
        let text_len: usize = blocks
            .iter()
            .map(|block| match block {
                ChangelogBlock::Heading(text)
                | ChangelogBlock::Subheading(text)
                | ChangelogBlock::Paragraph(text)
                | ChangelogBlock::Bullet(text)
                | ChangelogBlock::Code(text) => text.len(),
                ChangelogBlock::Divider => 0,
            })
            .sum();
        assert!(text_len <= MAX_CHANGELOG_NOTES_BYTES + 32, "{text_len}");
    }
}
