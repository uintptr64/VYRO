//! The macOS login item: a per-user `LaunchAgent` plist.
//!
//! Electron's `setLoginItemSettings({openAtLogin})` uses `SMAppService` (macOS 13+) or the
//! older `LSSharedFileList`. A `LaunchAgent` in `~/Library/LaunchAgents` is the documented,
//! inspectable equivalent that works on every supported version and needs no entitlement,
//! which matters because this binary is not signed as an app bundle yet.
//!
//! The plist is written with a hand-written, minimal XML body rather than a plist crate: it
//! is four keys, and a dependency for that would be worse than the twenty lines below.

use std::path::Path;

use ytm_core::CoreError;

use crate::autostart::AutostartState;
#[cfg(test)]
use crate::autostart::ENTRY_NAME;

/// The label the agent registers under, from the single application identity.
pub const LABEL: &str = ytm_core::identity::MACOS_BUNDLE_ID;

/// `~/Library/LaunchAgents/<label>.plist`.
pub(crate) fn plist_path() -> Option<std::path::PathBuf> {
    std::env::var("HOME").ok().filter(|home| !home.is_empty()).map(|home| {
        Path::new(&home).join("Library").join("LaunchAgents").join(format!("{LABEL}.plist"))
    })
}

/// The plist body for an executable.
pub(crate) fn plist(executable: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{}</string>\n\
         \t\t<string>--autostart</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Interactive</string>\n\
         </dict>\n\
         </plist>\n",
        xml_escape(&executable.display().to_string())
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Reads the current state.
pub(crate) fn state() -> Result<AutostartState, CoreError> {
    let Some(path) = plist_path() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no login item"));
    };
    if !path.is_file() {
        return Ok(AutostartState { enabled: false, executable: None, location: Some(path) });
    }
    let contents = std::fs::read_to_string(&path)
        .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
    let executable = contents
        .split("<key>ProgramArguments</key>")
        .nth(1)
        .and_then(|rest| rest.split("<string>").nth(1))
        .and_then(|rest| rest.split("</string>").next())
        .map(|value| {
            std::path::PathBuf::from(
                value.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">"),
            )
        });
    Ok(AutostartState { enabled: true, executable, location: Some(path) })
}

/// Writes or removes the agent.
pub(crate) fn set_enabled(enabled: bool, executable: &Path) -> Result<AutostartState, CoreError> {
    let Some(path) = plist_path() else {
        return Err(CoreError::Unavailable("$HOME is not set, so there is no login item to write"));
    };
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
        }
        return Ok(AutostartState { enabled: false, executable: None, location: Some(path) });
    }
    let desired = plist(executable);
    if std::fs::read_to_string(&path).ok().as_deref() == Some(desired.as_str()) {
        return Ok(AutostartState {
            enabled: true,
            executable: Some(executable.to_path_buf()),
            location: Some(path),
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| CoreError::Backend(format!("{}: {error}", parent.display())))?;
    }
    crate::autostart::write_atomic(&path, desired.as_bytes())?;
    Ok(AutostartState {
        enabled: true,
        executable: Some(executable.to_path_buf()),
        location: Some(path),
    })
}

/// The name used in the plist and the file, for the tests.
#[cfg(test)]
pub(crate) fn file_stem() -> &'static str {
    ENTRY_NAME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_is_a_valid_launch_agent() {
        let body = plist(Path::new("/Applications/vyro.app/Contents/MacOS/vyro"));
        assert!(body.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(body.contains("<key>Label</key>"));
        assert!(body.contains("<string>app.vyro.desktop</string>"));
        assert!(body.contains("<key>RunAtLoad</key>"));
        assert!(body.contains("<true/>"));
        assert!(body.contains("/Applications/vyro.app/Contents/MacOS/vyro"));
        assert!(body.trim_end().ends_with("</plist>"));
        // Balanced angle brackets: a once-over for a malformed document.
        assert_eq!(body.matches("<dict>").count(), body.matches("</dict>").count());
        assert_eq!(body.matches("<array>").count(), body.matches("</array>").count());
    }

    #[test]
    fn a_path_with_xml_metacharacters_is_escaped() {
        let body = plist(Path::new("/Applications/A & B <x>/ytmd"));
        assert!(body.contains("A &amp; B &lt;x&gt;"));
        assert!(!body.contains("<x>/ytmd"));
    }

    #[test]
    fn the_path_lives_under_the_users_library() {
        let path = plist_path().expect("HOME is set in tests");
        assert!(path.ends_with("Library/LaunchAgents/app.vyro.desktop.plist"), "{path:?}");
    }

    #[test]
    fn the_label_and_file_stem_agree() {
        assert_eq!(LABEL, "app.vyro.desktop");
        assert_eq!(file_stem(), "vyro");
    }
}
