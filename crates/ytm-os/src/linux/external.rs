//! Opens a URL in the user's browser.
//!
//! Tries, in order: `xdg-open`, `gio open`, `sensible-browser`. The URL is passed as one
//! `argv` element and no shell is involved, so the URL's contents can never become a
//! command (the policy in [`crate::external`] has already restricted it to http/https on
//! an allowed host anyway).

use std::process::{Command, Stdio};

use ytm_core::CoreError;

pub(crate) fn open(url: &str) -> Result<(), CoreError> {
    let candidates: [(&str, &[&str]); 3] =
        [("xdg-open", &[]), ("gio", &["open"]), ("sensible-browser", &[])];
    for (program, prefix) in candidates {
        let Ok(mut child) = Command::new(program)
            .args(prefix)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        // Do not wait for a browser to exit: it may outlive us, and a browser that fails
        // immediately is reported by nothing the user sees anyway.
        let waiter =
            std::thread::Builder::new().name("ytm-open-external".into()).spawn(move || {
                let _ = child.wait();
            });
        let _ = waiter;
        return Ok(());
    }
    Err(CoreError::Unavailable("no browser launcher (tried xdg-open, gio, sensible-browser)"))
}
