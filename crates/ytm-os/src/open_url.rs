//! The `open-url` request translation shared by every platform entry point (F022).
//!
//! macOS delivers `ytmd://` links through the `kInternetEventClass`/`kAEGetURL` Apple
//! event (`macos::open_url`), Windows/Linux through the second-instance argv tail. Both
//! paths produce the same [`OsRequest`] through this function so hostile URLs are
//! rejected identically.

use crate::OsRequest;
use crate::deeplink::DeepLink;

/// Turns a URL delivered by an OS open-url event into the request the front end handles.
pub fn request_for_open_url(url: &str) -> OsRequest {
    match DeepLink::parse(url) {
        Ok(link) => OsRequest::DeepLink(link),
        Err(error) => OsRequest::DeepLinkRejected(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f022_open_url_events_use_the_same_validated_deep_link_path() {
        let request = request_for_open_url("ytmd://play/abc123/PL1");
        match &request {
            OsRequest::DeepLink(DeepLink::Play { video_id, playlist_id }) => {
                assert_eq!(video_id.as_str(), "abc123");
                assert_eq!(playlist_id.as_deref(), Some("PL1"));
            }
            other => panic!("expected a DeepLink, got {other:?}"),
        }
        for hostile in ["", "ytmd://play/", "file:///etc/passwd", "ytmd://../x"] {
            assert!(
                matches!(request_for_open_url(hostile), OsRequest::DeepLinkRejected(_)),
                "{hostile} must be rejected"
            );
        }
    }
}
