//! Registering the `ytmd://` protocol handler (spec §25.1, F231).
//!
//! The original called `app.setAsDefaultProtocolClient("ytmd", process.execPath)` from
//! `Initialized`, in dev builds too, and `handleYTMDProtocol` then acted on whatever the OS
//! passed it. That split is kept: this module only *registers*, the parsing lives in
//! [`crate::deeplink`] and the dispatch in [`crate::OsLayer::handle_deep_link`].
//!
//! | Platform | Mechanism | Written by |
//! | --- | --- | --- |
//! | Linux | `~/.local/share/applications/vyro.desktop` with `MimeType=x-scheme-handler/ytmd;`, then `xdg-mime default` only when the user registers | [`crate::linux::protocol`] |
//! | Windows | `HKCU\Software\Classes\ytmd` with `URL Protocol` and `shell\open\command` | [`crate::windows_impl::protocol`] |
//! | macOS | the `CFBundleURLTypes` entry in the bundle's `Info.plist` | [`crate::macos::protocol`] |
//!
//! Two things differ from the original, both in `docs/DECISIONS.md`:
//!
//! * registration is **idempotent and reversible** ([`ProtocolHandler::unregister`]), so a
//!   dev build can be removed again;
//! * the macOS path cannot register itself from a bare binary (a bundle's `Info.plist` is
//!   signed), so it reports `Unavailable` instead of silently failing.

use std::path::{Path, PathBuf};

use ytm_core::CoreError;

/// The scheme the app answers to (spec §1).
pub const SCHEME: &str = "ytmd";

/// What the OS has on record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolState {
    /// Whether this application is the registered handler for `ytmd://`.
    pub registered: bool,
    /// The executable the handler launches, when it could be read back.
    pub executable: Option<PathBuf>,
    /// The file or registry key that holds the registration.
    pub location: Option<PathBuf>,
}

impl ProtocolState {
    /// The state of a platform where the scheme cannot be registered.
    pub const fn unsupported() -> Self {
        Self { registered: false, executable: None, location: None }
    }
}

/// What a registration request should do given the existing handler command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolDecision {
    /// Nothing is registered; write our command.
    Register,
    /// The existing command already belongs to this installation.
    AlreadyOurs,
    /// Another application (for example the Electron original) owns `ytmd://`.
    NeedsUserConsent {
        /// Executable the foreign command launches.
        existing: PathBuf,
    },
}

/// What unregistering should do given the existing handler command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallDecision {
    /// No handler is registered.
    Absent,
    /// The handler is ours and should be removed (or restored by the caller).
    Ours,
    /// Another application owns the scheme; leave it untouched.
    Foreign(PathBuf),
}

/// The command Windows stores under `shell\open\command`: `"<exe>" "%1"`, with the
/// path quoted and `%1` quoted as one argument.
pub fn protocol_command(executable: &Path) -> Result<String, CoreError> {
    let text = executable.to_string_lossy();
    if text.is_empty()
        || text.contains('"')
        || text.chars().any(|ch| ch.is_control())
        || text.contains('%')
    {
        return Err(CoreError::InvalidArgument(
            "the protocol handler executable path is empty or contains unsupported characters"
                .into(),
        ));
    }
    Ok(format!("\"{text}\" \"%1\""))
}

/// Extracts the executable from a Windows `shell\open\command` value.
pub fn command_executable(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let path = &rest[..end];
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let first = trimmed.split_whitespace().next()?;
    (!first.is_empty()).then(|| PathBuf::from(first))
}

fn normalise_path(path: &Path) -> String {
    path.to_string_lossy().trim_matches('"').replace('/', "\\").to_ascii_lowercase()
}

fn split_windows_path(path: &Path) -> (String, String) {
    let raw = path.to_string_lossy().replace('/', "\\");
    let raw = raw.trim_matches('"');
    match raw.rfind('\\') {
        Some(index) => (raw[..index].to_ascii_lowercase(), raw[index + 1..].to_ascii_lowercase()),
        None => (String::new(), raw.to_ascii_lowercase()),
    }
}

fn is_our_install(path: &Path, executable: &Path) -> bool {
    if normalise_path(path) == normalise_path(executable) {
        return true;
    }
    let (parent, name) = split_windows_path(path);
    let (our_parent, _) = split_windows_path(executable);
    !parent.is_empty() && parent == our_parent && (name == "vyro.cmd" || name == "vyro.exe")
}

/// Decides whether registering `executable` may replace the existing command.
pub fn registration_decision(
    existing_command: Option<&str>,
    executable: &Path,
) -> ProtocolDecision {
    let Some(existing) = existing_command.and_then(command_executable) else {
        return ProtocolDecision::Register;
    };
    if is_our_install(&existing, executable) {
        ProtocolDecision::AlreadyOurs
    } else {
        ProtocolDecision::NeedsUserConsent { existing }
    }
}

/// Decides whether uninstall may remove the existing protocol registration.
pub fn uninstall_decision(existing_command: Option<&str>, executable: &Path) -> UninstallDecision {
    let Some(existing) = existing_command.and_then(command_executable) else {
        return UninstallDecision::Absent;
    };
    if is_our_install(&existing, executable) {
        UninstallDecision::Ours
    } else {
        UninstallDecision::Foreign(existing)
    }
}

/// The protocol registration for this platform.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProtocolHandler;

impl ProtocolHandler {
    /// A handler handle. Touches nothing until a method is called.
    pub const fn new() -> Self {
        Self
    }

    /// Reads the current registration without changing it.
    pub fn state(&self) -> Result<ProtocolState, CoreError> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::protocol::state()
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows_impl::protocol::state()
        }
        #[cfg(target_os = "macos")]
        {
            crate::macos::protocol::state()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            Err(CoreError::Unavailable("protocol registration"))
        }
    }

    /// Registers `executable` as the `ytmd://` handler. Idempotent.
    pub fn register(&self, executable: &Path) -> Result<ProtocolState, CoreError> {
        if executable.as_os_str().is_empty() {
            return Err(CoreError::InvalidArgument(
                "cannot register a protocol handler without an executable path".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            crate::linux::protocol::register(executable)
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows_impl::protocol::register(executable)
        }
        #[cfg(target_os = "macos")]
        {
            crate::macos::protocol::register(executable)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = executable;
            Err(CoreError::Unavailable("protocol registration"))
        }
    }

    /// Registers only when allowed: an existing foreign handler (for example the
    /// installed Electron original) requires `allow_takeover == true` (the user's
    /// explicit choice in the installer or `--force-protocol`).
    pub fn register_checked(
        &self,
        executable: &Path,
        allow_takeover: bool,
    ) -> Result<ProtocolState, CoreError> {
        if executable.as_os_str().is_empty() {
            return Err(CoreError::InvalidArgument(
                "cannot register a protocol handler without an executable path".into(),
            ));
        }
        let state = self.state()?;
        if state.registered
            && let Some(existing) = state.executable.as_deref()
            && !crate::protocol::same_executable(existing, executable)
            && !allow_takeover
        {
            return Err(CoreError::InvalidArgument(format!(
                "ytmd:// is already handled by {}; use the installer option or --force-protocol to replace it",
                existing.display()
            )));
        }
        self.register(executable)
    }

    /// Removes the registration. Used by a dev build's cleanup and by the tests.
    pub fn unregister(&self) -> Result<ProtocolState, CoreError> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::protocol::unregister()
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows_impl::protocol::unregister()
        }
        #[cfg(target_os = "macos")]
        {
            crate::macos::protocol::unregister()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            Err(CoreError::Unavailable("protocol registration"))
        }
    }
}

/// Whether two paths point at the same executable (case-insensitive on Windows-style paths).
pub fn same_executable(left: &Path, right: &Path) -> bool {
    is_our_install(left, right)
}

/// The Linux desktop entry that declares the scheme handler.
///
/// `%u` is the single-URL field code: the desktop environment substitutes the clicked link
/// there, one `argv` element, so nothing is ever shell-parsed. `NoDisplay=true` keeps the
/// entry out of the application menu (it is not a launcher), which is what Electron's
/// protocol registration also produces.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_desktop_entry(executable: &Path) -> String {
    let display_name = ytm_core::identity::DISPLAY_NAME;
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.5\n\
         Name={display_name}\n\
         Comment=YouTube Music player\n\
         Exec={} %u\n\
         Terminal=false\n\
         NoDisplay=true\n\
         MimeType=x-scheme-handler/{SCHEME};\n\
         StartupNotify=false\n",
        crate::autostart::desktop_entry_quote(&executable.to_string_lossy())
    )
}

/// `~/.local/share/applications/vyro.desktop`, honouring `$XDG_DATA_HOME`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_desktop_file() -> Option<PathBuf> {
    let data_home = match std::env::var("XDG_DATA_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => PathBuf::from(home).join(".local").join("share"),
            _ => return None,
        },
    };
    Some(data_home.join("applications").join(ytm_core::identity::DESKTOP_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_entry_declares_the_scheme_and_takes_one_url() {
        let entry = linux_desktop_entry(Path::new("/usr/bin/vyro"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("MimeType=x-scheme-handler/ytmd;"), "{entry}");
        assert!(entry.contains("Exec=\"/usr/bin/vyro\" %u"), "{entry}");
        assert!(entry.contains("NoDisplay=true"), "{entry}");
        assert!(entry.contains("Terminal=false"), "{entry}");
        assert_eq!(SCHEME, "ytmd");
    }

    #[test]
    fn a_path_with_spaces_stays_one_quoted_argument() {
        let entry = linux_desktop_entry(Path::new("/opt/My App/vyro"));
        assert!(entry.contains("Exec=\"/opt/My App/vyro\" %u"), "{entry}");
    }

    #[test]
    fn windows_protocol_command_quotes_the_exe_and_percent_one() {
        let command = protocol_command(Path::new("C:\\Program Files\\vyro\\vyro.exe"))
            .expect("path is valid");
        assert_eq!(command, "\"C:\\Program Files\\vyro\\vyro.exe\" \"%1\"");
        assert_eq!(
            command_executable(&command),
            Some(PathBuf::from("C:\\Program Files\\vyro\\vyro.exe"))
        );
        assert!(protocol_command(Path::new("bad\"path")).is_err());
        assert!(protocol_command(Path::new("bad\npath")).is_err());
        assert!(protocol_command(Path::new("C:\\100%\\app.exe")).is_err());
    }

    #[test]
    fn registration_never_steals_the_electron_handlers_scheme_without_consent() {
        let ours = Path::new("C:\\Users\\u\\AppData\\Local\\Programs\\vyro\\vyro.exe");
        let electron = "\"C:\\Users\\u\\AppData\\Local\\Programs\\youtube-music-desktop-app\\youtube-music-desktop-app.exe\" \"%1\"";
        assert_eq!(
            registration_decision(Some(electron), ours),
            ProtocolDecision::NeedsUserConsent {
                existing: PathBuf::from(
                    "C:\\Users\\u\\AppData\\Local\\Programs\\youtube-music-desktop-app\\youtube-music-desktop-app.exe"
                )
            }
        );
        assert_eq!(registration_decision(None, ours), ProtocolDecision::Register);
        assert_eq!(
            registration_decision(
                Some("\"C:\\Users\\u\\AppData\\Local\\Programs\\vyro\\vyro.cmd\" \"%1\""),
                ours
            ),
            ProtocolDecision::AlreadyOurs
        );
        assert_eq!(
            uninstall_decision(Some(electron), ours),
            UninstallDecision::Foreign(PathBuf::from(
                "C:\\Users\\u\\AppData\\Local\\Programs\\youtube-music-desktop-app\\youtube-music-desktop-app.exe"
            ))
        );
        assert_eq!(
            uninstall_decision(
                Some("\"C:\\Users\\u\\AppData\\Local\\Programs\\vyro\\vyro.cmd\" \"%1\""),
                ours
            ),
            UninstallDecision::Ours
        );
        assert_eq!(uninstall_decision(None, ours), UninstallDecision::Absent);
    }

    #[test]
    fn an_empty_executable_is_refused_before_anything_is_written() {
        let error = ProtocolHandler::new().register(Path::new("")).unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)), "{error:?}");
    }

    #[test]
    fn the_desktop_file_lives_under_the_data_home() {
        let path = linux_desktop_file().expect("HOME is set in tests");
        assert!(path.ends_with("applications/vyro.desktop"), "{path:?}");
    }
}
