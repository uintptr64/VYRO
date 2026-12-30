//! Linux backends: MPRIS, `org.freedesktop.Notifications`, autostart, shortcuts and the
//! browser launcher.
//!
//! Everything here talks D-Bus through `zbus`'s blocking API or writes to `$HOME` (via
//! `autostart`); nothing links a GUI toolkit, so `ytm-os` stays usable from a webview
//! shell, a native UI or a headless test.

pub(crate) mod autostart;
pub(crate) mod external;
pub(crate) mod mpris;
pub(crate) mod notifications;
pub(crate) mod protocol;
pub(crate) mod shortcuts;
pub(crate) mod tray;

/// The session bus, or an honest error.
pub(crate) fn session_bus() -> Result<zbus::blocking::Connection, ytm_core::CoreError> {
    zbus::blocking::Connection::session().map_err(|error| {
        ytm_core::CoreError::Unavailable(match error {
            zbus::Error::Address(_) => "D-Bus session bus (no DBUS_SESSION_BUS_ADDRESS)",
            zbus::Error::InputOutput(_) => "D-Bus session bus (socket)",
            _ => "D-Bus session bus",
        })
    })
}

/// Turns any `zbus` error into a `CoreError` with enough context to log.
pub(crate) fn dbus_error(what: &'static str, error: zbus::Error) -> ytm_core::CoreError {
    ytm_core::CoreError::Integration(format!("{what}: {error}"))
}
