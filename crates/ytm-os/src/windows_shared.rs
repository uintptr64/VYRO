//! Platform-neutral helpers for the Windows-only backends.
//!
//! These are compiled and tested on Linux as well, so the security descriptor SDDL and
//! the toast XML builder cannot drift from their tests just because the WinRT/Win32 calls
//! only compile on Windows.

#![cfg_attr(all(not(target_os = "windows"), not(test)), allow(dead_code))]

use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::Deref;

use crate::media::MediaControl;
use crate::notifications::{Notification, NotificationIcon};
use ytm_core::RepeatMode;

/// An FFI value that points into memory the caller still owns.
///
/// Some `windows` types free what they point at when dropped (`PROPVARIANT` calls
/// `PropVariantClear`, which `CoTaskMemFree`s a `VT_LPWSTR`). One that merely borrows a
/// Rust buffer must never run that destructor, or the buffer is freed twice. This wrapper
/// never drops the value, and its lifetime keeps the buffer alive for as long as the
/// value can be read.
pub(crate) struct Borrowing<'a, T> {
    value: ManuallyDrop<T>,
    buffer: PhantomData<&'a [u16]>,
}

impl<'a, T> Borrowing<'a, T> {
    /// `make` receives the buffer's pointer and must store it without taking ownership of
    /// anything else: whatever `T` owns is leaked, never dropped.
    pub(crate) fn new(buffer: &'a [u16], make: impl FnOnce(*mut u16) -> T) -> Self {
        Self { value: ManuallyDrop::new(make(buffer.as_ptr().cast_mut())), buffer: PhantomData }
    }
}

impl<T> Deref for Borrowing<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

/// The reason shown by the installer and Settings when a shortcut step fails.
pub(crate) fn step_error(step: &str, hresult: i32, message: &str) -> String {
    format!("{step} failed: HRESULT 0x{:08X} {}", hresult as u32, message.trim())
}

/// Builds a protected DACL granting full access only to the current user's explicit
/// SID, plus a medium mandatory integrity label (`NO_WRITE_UP`).
///
/// Used for our named pipes (single-instance and companion IPC). The ACE deliberately
/// names the user SID instead of the Owner Rights SID (`OW`): when a process runs
/// elevated, Windows sets the default object owner to the Administrators group, so an
/// `OW`-only DACL would deny a normal, non-elevated client token of the *same* user.
/// An explicit user SID ACE allows both elevated and filtered tokens of that user while
/// still excluding every other local user; the protected (`P`) DACL blocks inherited
/// ACEs. The explicit medium mandatory label keeps a pipe created by an elevated
/// (high-integrity) process writable by a normal medium-integrity client of the same
/// user; without it the object inherits the creator's high label and the default
/// `NO_WRITE_UP` policy blocks medium-integrity writes even when the DACL allows them.
/// Low-integrity processes still cannot write, and other users remain denied by the DACL.
pub fn pipe_security_sddl(user_sid: &str) -> Result<String, &'static str> {
    let Some(rest) = user_sid.strip_prefix("S-1-") else {
        return Err("invalid user SID for the pipe security descriptor");
    };
    if user_sid.len() > 184
        || !rest.bytes().next().is_some_and(|byte| byte.is_ascii_digit())
        || !rest.bytes().all(|byte| byte == b'-' || byte.is_ascii_digit())
    {
        return Err("invalid user SID for the pipe security descriptor");
    }
    Ok(format!("D:P(A;;GA;;;{user_sid})S:(ML;;NW;;;ME)"))
}

/// `PIPE_REJECT_REMOTE_CLIENTS`: remote SMB clients may not connect to the pipe.
pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;

/// The toast XML for a Windows notification (spec §18).
///
/// Every interpolated value is XML-escaped: a track title is attacker-controlled content
/// from YouTube Music and may contain `&` or `<`.
pub fn toast_xml(notification: &Notification) -> String {
    let mut body = String::from("<toast><visual><binding template=\"ToastGeneric\">");
    if let NotificationIcon::FilePath(path) = &notification.icon {
        body.push_str("<image placement=\"appLogoOverride\" src=\"");
        body.push_str(&xml_escape(&toast_image_src(path)));
        body.push_str("\"/>");
    }
    body.push_str("<text>");
    body.push_str(&xml_escape(&notification.title));
    body.push_str("</text><text>");
    body.push_str(&xml_escape(&notification.body));
    body.push_str("</text></binding></visual>");
    let mut audio = String::from("<audio silent=\"true\"/>");
    if !notification.silent {
        audio = String::from("<audio src=\"ms-winsoundevent:Notification.Default\"/>");
    }
    body.push_str(&audio);
    body.push_str("</toast>");
    body
}

/// The SMTC auto-repeat request mapped to a media control (F318).
pub fn smtc_repeat_control(mode: SmtcRepeatMode) -> MediaControl {
    MediaControl::SetLoop(match mode {
        SmtcRepeatMode::None => RepeatMode::None,
        SmtcRepeatMode::Track => RepeatMode::One,
        SmtcRepeatMode::List => RepeatMode::All,
    })
}

/// The SMTC shuffle toggle mapped to a media control (F318).
pub fn smtc_shuffle_control(enabled: bool) -> MediaControl {
    MediaControl::SetShuffle(enabled)
}

/// Platform-neutral mirror of `Windows.Media.MediaPlaybackAutoRepeatMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtcRepeatMode {
    /// Repeat off.
    None,
    /// Repeat one track.
    Track,
    /// Repeat the queue.
    List,
}

/// Converts a local Windows path into the absolute `file:///` URI a desktop toast needs.
///
/// Microsoft's desktop toast quickstart requires local images to be absolute and prefixes
/// them with `file:///`; a bare `C:\...` string is parsed as a URI with scheme `c:` and
/// the image is not shown.
pub fn toast_image_src(path: &str) -> String {
    let normalised = path.replace('\\', "/");
    let lower = normalised.to_ascii_lowercase();
    if ["file://", "http://", "https://", "ms-appx://", "ms-appdata://"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return normalised;
    }
    let mut encoded = String::with_capacity(normalised.len() + 8);
    for byte in normalised.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                *byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'/'
                    | b':'
                    | b'&'
                    | b'='
                    | b'+'
                    | b','
                    | b'@'
                    | b'!'
                    | b'$'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b';'
            );
        if keep {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    if let Some(unc) = encoded.strip_prefix("//") {
        format!("file://{unc}")
    } else if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Escapes a string for inclusion in an XML text node or attribute value.
pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Control characters are not legal XML 1.0 and would make LoadXml fail.
            other if (other as u32) < 0x20 && other != '\t' && other != '\n' && other != '\r' => {
                out.push(' ');
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_borrowing_value_never_runs_the_destructor() {
        struct Frees<'a>(*mut u16, &'a std::cell::Cell<u32>);
        impl Drop for Frees<'_> {
            fn drop(&mut self) {
                self.1.set(self.1.get() + 1);
            }
        }
        let drops = std::cell::Cell::new(0);
        let buffer = [b'a' as u16, 0];
        {
            let value = Borrowing::new(&buffer, |pointer| Frees(pointer, &drops));
            assert_eq!(value.0.cast_const(), buffer.as_ptr());
        }
        assert_eq!(drops.get(), 0);
    }

    #[test]
    fn step_errors_name_the_step_and_the_hresult() {
        assert_eq!(
            step_error("IPersistFile::Save", 0x8007_0005_u32 as i32, "Access is denied.\r\n"),
            "IPersistFile::Save failed: HRESULT 0x80070005 Access is denied."
        );
    }
    use crate::notifications::NotificationUrgency;

    fn sample() -> Notification {
        Notification {
            title: "Song".into(),
            body: "Artist".into(),
            silent: true,
            urgency: NotificationUrgency::Low,
            timeout_ms: 5_000,
            icon: NotificationIcon::None,
        }
    }

    #[test]
    fn smtc_loop_and_shuffle_requests_map_to_media_controls() {
        assert_eq!(
            smtc_repeat_control(SmtcRepeatMode::None),
            MediaControl::SetLoop(RepeatMode::None)
        );
        assert_eq!(
            smtc_repeat_control(SmtcRepeatMode::Track),
            MediaControl::SetLoop(RepeatMode::One)
        );
        assert_eq!(
            smtc_repeat_control(SmtcRepeatMode::List),
            MediaControl::SetLoop(RepeatMode::All)
        );
        assert_eq!(smtc_shuffle_control(true), MediaControl::SetShuffle(true));
        assert_eq!(smtc_shuffle_control(false), MediaControl::SetShuffle(false));
    }

    #[test]
    fn the_pipe_dacl_is_owner_only_and_remote_clients_are_rejected() {
        let sddl = pipe_security_sddl("S-1-5-21-1000-2000-3000-1001").unwrap();
        assert_eq!(sddl, "D:P(A;;GA;;;S-1-5-21-1000-2000-3000-1001)S:(ML;;NW;;;ME)");
        // Medium mandatory label with NO_WRITE_UP: a non-elevated client of the same
        // user can write to a pipe created by the elevated app, while low integrity
        // remains unable to write.
        assert!(sddl.contains("S:(ML;;NW;;;ME)"), "{sddl}");
        // An explicit user SID (not OW) keeps same-user non-elevated clients working
        // when the server process is elevated, and grants no broad group.
        assert!(!sddl.contains("OW"), "{sddl}");
        for broad in [";;;WD", ";;;BU", ";;;AU", ";;;AN"] {
            assert!(!sddl.contains(broad), "{broad} must not be granted");
        }
        assert_eq!(sddl.matches("(A;;GA;;;").count(), 1);
        assert!(pipe_security_sddl("OW").is_err());
        assert!(pipe_security_sddl("S-1-5-21-1;WD").is_err());
        assert!(pipe_security_sddl("S-1-5-21-x").is_err());
        assert!(pipe_security_sddl("").is_err());
        assert_eq!(PIPE_REJECT_REMOTE_CLIENTS, 0x0000_0008);
    }

    #[test]
    fn the_toast_is_a_toast_generic_with_the_title_and_the_artist() {
        let xml = toast_xml(&sample());
        assert!(xml.starts_with("<toast>"));
        assert!(xml.contains("ToastGeneric"));
        assert!(xml.contains("<text>Song</text>"));
        assert!(xml.contains("<text>Artist</text>"));
        assert!(xml.contains("<audio silent=\"true\"/>"));
        assert!(xml.ends_with("</toast>"));
    }

    #[test]
    fn a_loud_notification_uses_the_default_sound_and_an_icon_path_is_escaped() {
        let mut notification = sample();
        notification.silent = false;
        notification.icon = NotificationIcon::FilePath("C:\\a&b\\icon.jpg".into());
        let xml = toast_xml(&notification);
        assert!(xml.contains("ms-winsoundevent:Notification.Default"));
        assert!(xml.contains("file:///C:/a&amp;b/icon.jpg"), "{xml}");
        assert_eq!(
            toast_image_src("C:\\Users\\A B\\Temp\\vyro.jpg"),
            "file:///C:/Users/A%20B/Temp/vyro.jpg"
        );
        assert_eq!(toast_image_src("\\\\server\\share\\art.jpg"), "file://server/share/art.jpg");
    }

    #[test]
    fn xml_escaping_protects_against_titles_with_markup() {
        let mut notification = sample();
        notification.title = "A & B <script>alert(\"x\")</script>".into();
        let xml = toast_xml(&notification);
        assert!(!xml.contains("<script>"), "{xml}");
        assert!(xml.contains("A &amp; B &lt;script&gt;"));
        assert!(xml.contains("&quot;x&quot;"));
        assert_eq!(xml_escape("it's"), "it&apos;s");
        assert_eq!(xml_escape("a\u{1}b"), "a b");
    }
}
