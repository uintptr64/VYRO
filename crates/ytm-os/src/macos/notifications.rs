//! macOS notifications (spec §18).
//!
//! `UNUserNotificationCenter` with a `UNMutableNotificationContent`: title, body, no sound
//! (`silent: true`), and the artwork attached as a `UNNotificationAttachment` from a
//! temporary JPEG file.
//!
//! macOS requires the process to be a signed `.app` with a bundle identifier before the
//! notification centre will deliver anything to it; a bare binary is refused. That is
//! reported as an `Unavailable` error from `show` and logged by the caller, rather than
//! silently doing nothing — a user who turns the setting on deserves to know why it does
//! not appear. `docs/DECISIONS.md` D-024 records it.

use objc2_foundation::{NSArray, NSString, NSURL};
use objc2_user_notifications::{
    UNMutableNotificationContent, UNNotificationAttachment, UNNotificationRequest,
    UNNotificationSound, UNUserNotificationCenter,
};
use ytm_core::CoreError;

use crate::notifications::{Notification, NotificationIcon};

/// The bundle identifier the notification centre files the app under.
#[cfg(test)]
pub const BUNDLE_ID: &str = ytm_core::identity::MACOS_BUNDLE_ID;

/// Shows the notification through `UNUserNotificationCenter`.
///
/// The content is built from the same [`Notification`] the other platforms use, so the
/// title/body/silence rules cannot drift. `silent: true` simply omits the sound; the
/// artwork (if any) is attached as a `UNNotificationAttachment` from a temporary JPEG file.
///
/// macOS refuses to deliver notifications to a process that is not a signed `.app` bundle,
/// and `addNotificationRequest` reports that asynchronously. The bundle check below turns
/// the common case (a dev build, a plain binary) into an immediate, explained error instead
/// of a silently dropped toast.
pub(crate) fn show(notification: &Notification) -> Result<(), CoreError> {
    if std::env::var("__CFBundleIdentifier").is_err() {
        return Err(CoreError::Unavailable(
            "macOS notifications (the app must run from a signed .app bundle)",
        ));
    }
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(&notification.title));
    content.setBody(&NSString::from_str(&notification.body));
    // `silent: true` is the absence of a sound; a loud one uses the default.
    if !notification.silent {
        content.setSound(Some(&UNNotificationSound::defaultSound()));
    }
    let attachment_path: Option<std::path::PathBuf> = match &notification.icon {
        NotificationIcon::JpegBase64(data) => Some(write_icon_file(data)?),
        NotificationIcon::FilePath(path) => Some(std::path::PathBuf::from(path)),
        NotificationIcon::None => None,
    };
    if let Some(path) = attachment_path {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.display().to_string()));
        // SAFETY: the attachment identifier is unique per notification, and `url` points at
        // the JPEG this function just wrote.
        let attachment = unsafe {
            UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                &NSString::from_str("artwork"),
                &url,
                None,
            )
        };
        if let Ok(attachment) = attachment {
            // A one-element array holding a reference to the retained attachment.
            let array = NSArray::from_slice(&[&*attachment]);
            content.setAttachments(&array);
        }
        let _ = std::fs::remove_file(&path);
    }
    let identifier = NSString::from_str(&format!(
        "vyro-track-{}-{}",
        std::process::id(),
        notification.timeout_ms
    ));
    // A nil trigger delivers immediately.
    let request =
        UNNotificationRequest::requestWithIdentifier_content_trigger(&identifier, &content, None);
    // The completion handler is `None`, so the call only enqueues the notification;
    // delivery errors surface in the system log.
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&request, None);
    Ok(())
}

/// Writes base64 JPEG bytes to a temp file the notification centre can attach.
fn write_icon_file(base64: &str) -> Result<std::path::PathBuf, CoreError> {
    let bytes = decode_base64(base64)
        .ok_or_else(|| CoreError::InvalidArgument("notification artwork is not base64".into()))?;
    let path = std::env::temp_dir().join(format!(
        "vyro-notification-{}-{}.jpg",
        std::process::id(),
        bytes.len()
    ));
    std::fs::write(&path, &bytes)
        .map_err(|error| CoreError::Backend(format!("{}: {error}", path.display())))?;
    Ok(path)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    }
    let bytes: Vec<u8> = input.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|byte| **byte == b'=').count();
        let a = value(chunk[0])?;
        let b = value(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { value(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { value(chunk[3])? };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if pad < 2 {
            out.push((triple >> 8) as u8);
        }
        if pad < 1 {
            out.push(triple as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn outside_an_app_bundle_the_reason_is_explicit() {
        // A cargo test binary is not a bundle, so this must be the unavailable branch.
        let error = show(&sample()).unwrap_err();
        match error {
            CoreError::Unavailable(reason) => {
                assert!(reason.contains("bundle"), "{reason}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn artwork_is_written_where_the_centre_can_attach_it() {
        let path = write_icon_file(&crate::notifications::base64_encode(b"jpegbytes")).unwrap();
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"jpegbytes");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_bundle_id_matches_the_other_platforms() {
        assert_eq!(BUNDLE_ID, "app.vyro.desktop");
    }
}
