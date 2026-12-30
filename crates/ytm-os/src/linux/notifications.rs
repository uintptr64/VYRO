//! `org.freedesktop.Notifications` (spec §18).
//!
//! One `Notify` call per song change:
//!
//! ```text
//! Notify(app_name="VYRO", replaces_id=0, app_icon=<name or "">,
//!        summary=<track title>, body=<author>,
//!        actions=[], hints={"urgency": byte 0, "suppress-sound": true,
//!                           "image-data"/"image_path" for artwork},
//!        expire_timeout=5000)
//! ```
//!
//! `silent: true` becomes the `suppress-sound` hint, `urgency: "low"` becomes urgency `0`
//! and the 5 s auto-close becomes `expire_timeout=5000` (§18). The original also called
//! `notification.close()` after 5 s; passing the hint is the behaviour that works with a
//! daemon that honours it, and we do not spawn a timer to send a redundant `CloseNotification`
//! (D-022).

use std::collections::HashMap;

use ytm_core::CoreError;

use crate::linux::{dbus_error, session_bus};
use crate::notifications::{Notification, NotificationIcon};

/// The notification daemon's well-known name and interface.
pub const DESTINATION: &str = "org.freedesktop.Notifications";
/// The object path.
pub const PATH: &str = "/org/freedesktop/Notifications";
/// The interface.
pub const INTERFACE: &str = "org.freedesktop.Notifications";

pub(crate) fn show(notification: &Notification) -> Result<(), CoreError> {
    let connection = session_bus()?;
    let hints = hints_for(notification);
    let icon_name = "";
    let actions: Vec<String> = Vec::new();
    let _: u32 = connection
        .call_method(
            Some(DESTINATION),
            PATH,
            Some(INTERFACE),
            "Notify",
            &(
                crate::media::IDENTITY,
                0u32,
                icon_name,
                notification.title.as_str(),
                notification.body.as_str(),
                actions,
                hints,
                notification.timeout_ms as i32,
            ),
        )
        .map_err(|error| dbus_error("org.freedesktop.Notifications.Notify", error))?
        .body()
        .deserialize::<u32>()
        .map_err(|error| CoreError::Integration(format!("Notify reply: {error}")))?;
    Ok(())
}

/// The `hints` dictionary: the urgency byte, the silent flag and the artwork.
///
/// The values are `zbus::zvariant::OwnedValue` because the `Notify` signature is
/// `a{sv}` and the variants differ per key.
fn hints_for(notification: &Notification) -> HashMap<String, zbus::zvariant::OwnedValue> {
    let mut hints: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
    if let Ok(value) = zbus::zvariant::Value::from(notification.urgency.as_hint()).try_into() {
        hints.insert("urgency".into(), value);
    }
    if notification.silent
        && let Ok(value) = zbus::zvariant::Value::from(true).try_into()
    {
        hints.insert("suppress-sound".into(), value);
    }
    match &notification.icon {
        NotificationIcon::None => {}
        NotificationIcon::FilePath(path) => {
            if let Ok(value) = zbus::zvariant::Value::from(path.as_str()).try_into() {
                hints.insert("image_path".into(), value);
            }
        }
        NotificationIcon::JpegBase64(data) => {
            // The daemon wants the decoded bytes in an `(iiibiiay)` struct; decode here so
            // the raw image travels instead of a data URL it may not accept.
            if let Some(bytes) = decode_base64(data)
                && let Some(width) = jpeg_dimensions(&bytes).map(|(w, _)| w)
                && let Some((_, height)) = jpeg_dimensions(&bytes)
                && let Ok(value) = zbus::zvariant::Value::from(zbus::zvariant::Structure::from((
                    width as i32,
                    height as i32,
                    bytes.len() as i32,
                    true,
                    8,
                    3,
                    bytes,
                )))
                .try_into()
            {
                hints.insert("image-data".into(), value);
            }
        }
    }
    hints
}

/// Decodes standard base64 (RFC 4648 §4) — the inverse of `notifications::base64_encode`.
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

/// The pixel size from a JPEG's SOF marker, so the `image-data` hint can carry dimensions.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut index = 2;
    while index + 3 < bytes.len() {
        if bytes[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = bytes[index + 1];
        index += 2;
        match marker {
            // Standalone markers: no length field.
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xD9 | 0xDA => break,
            _ => {}
        }
        let length = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
        if length < 2 || index + length > bytes.len() {
            return None;
        }
        let is_sof = matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        );
        if is_sof && length >= 7 {
            let height = u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]) as u32;
            return Some((width, height));
        }
        index += length;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::{Notification, NotificationUrgency};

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
    fn hints_carry_urgency_and_silence() {
        let hints = hints_for(&sample());
        let urgency: u8 = hints.get("urgency").unwrap().clone().try_into().unwrap();
        assert_eq!(urgency, 0);
        let silent: bool = hints.get("suppress-sound").unwrap().clone().try_into().unwrap();
        assert!(silent);
        assert!(!hints.contains_key("image-data"));
        assert!(!hints.contains_key("image_path"));
    }

    #[test]
    fn a_file_icon_becomes_an_image_path_hint() {
        let mut notification = sample();
        notification.icon = NotificationIcon::FilePath("/tmp/a.png".into());
        let hints = hints_for(&notification);
        let path: String = hints.get("image_path").unwrap().clone().try_into().unwrap();
        assert_eq!(path, "/tmp/a.png");
    }

    #[test]
    fn base64_decoding_matches_the_encoder() {
        for data in [b"".as_slice(), b"f", b"fo", b"foo", b"foobar", &[0xFF, 0x00, 0xAA]] {
            let encoded = crate::notifications::base64_encode(data);
            assert_eq!(decode_base64(&encoded).unwrap(), data, "{encoded}");
        }
        assert_eq!(decode_base64("!!!!"), None);
        assert_eq!(decode_base64("abc"), None);
    }

    #[test]
    fn jpeg_dimensions_are_read_from_the_sof_marker() {
        // A minimal JFIF header: SOI, APP0 (len 16), SOF0 with 320x240, EOI.
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        jpeg.extend_from_slice(&[0u8; 14]);
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0xF0, 0x01, 0x40, 0x03]);
        jpeg.extend_from_slice(&[0u8; 8]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        assert_eq!(jpeg_dimensions(&jpeg), Some((320, 240)));
    }

    #[test]
    fn jpeg_dimensions_reject_non_jpeg_and_truncated_input() {
        assert_eq!(jpeg_dimensions(b"not a jpeg"), None);
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8]), None);
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x40, 0x08]), None);
    }
}
