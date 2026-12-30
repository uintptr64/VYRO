//! Start switches that leave one part of the desktop integration out, to find
//! which part a fault comes from. Set once, before anything is installed; a
//! part that is off is never installed, not installed and then removed.

use std::sync::OnceLock;

/// What the command line turned off.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Switches {
    /// `--no-taskbar`: no thumbnail buttons, progress or window subclass for them.
    pub no_taskbar: bool,
    /// `--no-media-controls`: no SMTC / MPRIS.
    pub no_media_controls: bool,
    /// `--no-tray`: no tray icon; closing the window quits.
    pub no_tray: bool,
    /// `--no-notifications`: no song-change notifications.
    pub no_notifications: bool,
}

impl Switches {
    /// Read the start switches from command-line arguments.
    pub fn parse<S: AsRef<str>>(args: &[S]) -> Self {
        let has = |name: &str| args.iter().any(|arg| arg.as_ref() == name);
        Self {
            no_taskbar: has("--no-taskbar"),
            no_media_controls: has("--no-media-controls"),
            no_tray: has("--no-tray"),
            no_notifications: has("--no-notifications"),
        }
    }

    /// The log line naming what is in use.
    pub fn describe(&self) -> String {
        let on = |off: bool| if off { "off" } else { "on" };
        format!(
            "start switches: taskbar={} media-controls={} tray={} notifications={}",
            on(self.no_taskbar),
            on(self.no_media_controls),
            on(self.no_tray),
            on(self.no_notifications)
        )
    }
}

static SWITCHES: OnceLock<Switches> = OnceLock::new();

/// Records the switches; only the first call counts.
pub fn set(switches: Switches) {
    let _ = SWITCHES.set(switches);
}

/// The switches of this process: nothing off unless [`set`] said so.
pub fn get() -> Switches {
    SWITCHES.get().copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_switch_turns_one_part_off() {
        assert_eq!(Switches::parse(&["app", "--hidden"]), Switches::default());
        let s = Switches::parse(&["app", "--no-tray", "--no-taskbar"]);
        assert!(s.no_tray && s.no_taskbar && !s.no_media_controls && !s.no_notifications);
        assert_eq!(
            s.describe(),
            "start switches: taskbar=off media-controls=on tray=off notifications=on"
        );
        let all = ["--no-media-controls", "--no-notifications"];
        let s = Switches::parse(&all);
        assert!(s.no_media_controls && s.no_notifications);
    }
}
