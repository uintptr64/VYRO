//! `ytmd://` deep links (spec §25.1).
//!
//! The original parsed `url.split("://")[1]` and understood exactly one route:
//! `ytmd://play/<videoId>/<playlistId>`, where the playlist id is optional. Everything
//! else was ignored silently. The rewrite keeps the same accepted surface but parses it
//! properly and reports what it did not understand, so a mistyped link is visible in
//! the log instead of vanishing.

use std::fmt;

/// Maximum length of a deep link accepted from the OS.
///
/// A protocol handler can be invoked by any web page or local process; rejecting absurd
/// lengths before parsing keeps hostile input bounded.
pub const MAX_DEEP_LINK_LENGTH: usize = 4096;

/// A parsed `ytmd://` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLink {
    /// Play a video, optionally from a playlist.
    Play {
        /// Video id.
        video_id: String,
        /// Playlist id, when the link carried one.
        playlist_id: Option<String>,
    },
}

/// A deep link that could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeepLinkError {
    /// The URL does not start with `ytmd://`.
    #[error("not a ytmd:// url: {0}")]
    NotOurScheme(String),
    /// The URL is longer than [`MAX_DEEP_LINK_LENGTH`].
    #[error("ytmd:// url is too long ({} bytes)", MAX_DEEP_LINK_LENGTH)]
    TooLong,
    /// The scheme matched but there is no route.
    #[error("no ytmd:// route: {0}")]
    UnknownRoute(String),
    /// The route matched but a required id is empty.
    #[error("ytmd://{0} needs a {1}")]
    MissingArgument(String, &'static str),
    /// An id contains characters no YouTube id can contain.
    ///
    /// The original concatenated whatever it found into a navigation request. A protocol
    /// handler is reachable from any web page, so an id is validated before it reaches the
    /// player; see `docs/DECISIONS.md` D-023.
    #[error("ytmd://{0} has an invalid {1}")]
    InvalidArgument(String, &'static str),
}

impl DeepLink {
    /// Parses a `ytmd://` URL.
    ///
    /// Accepts a trailing slash, ignores query strings and fragments (the original
    /// did not look at them either), and treats an empty playlist segment as absent.
    pub fn parse(url: &str) -> Result<Self, DeepLinkError> {
        if url.len() > MAX_DEEP_LINK_LENGTH {
            return Err(DeepLinkError::TooLong);
        }
        let rest = url
            .strip_prefix("ytmd://")
            .or_else(|| url.strip_prefix("YTMD://"))
            .ok_or_else(|| DeepLinkError::NotOurScheme(url.to_string()))?;
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        let mut segments = rest.split('/');
        let route = segments.next().unwrap_or("").trim();
        match route {
            "play" | "PLAY" => {
                let video_id = segments.next().unwrap_or("").trim();
                if video_id.is_empty() {
                    return Err(DeepLinkError::MissingArgument("play".into(), "video id"));
                }
                let video_id = checked_id(video_id, "video id")?;
                let playlist_id = match segments.next().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(playlist) => Some(checked_id(playlist, "playlist id")?),
                    None => None,
                };
                Ok(DeepLink::Play { video_id, playlist_id })
            }
            other => Err(DeepLinkError::UnknownRoute(other.to_string())),
        }
    }

    /// The command this link turns into, once a player exists.
    pub fn to_command(&self) -> ytm_core::Command {
        match self {
            DeepLink::Play { video_id, playlist_id } => {
                ytm_core::Command::Navigate(ytm_core::NavigateTarget {
                    video_id: video_id.clone(),
                    playlist_id: playlist_id.clone(),
                    as_video: false,
                })
            }
        }
    }

    /// Builds the canonical `ytmd://play/...` string, used by Discord presence.
    pub fn play_url(video_id: &str, playlist_id: Option<&str>) -> String {
        match playlist_id {
            Some(playlist) if !playlist.is_empty() => format!("ytmd://play/{video_id}/{playlist}"),
            _ => format!("ytmd://play/{video_id}"),
        }
    }
}

/// Rejects an id that no YouTube id could be.
///
/// Video and playlist ids are `[A-Za-z0-9_-]` (an album or radio id adds `+` and `.`);
/// anything else — a percent escape, a slash, a control character, a `..` segment, a
/// shell metacharacter — is a link the player would only ever reject, and refusing it here
/// keeps it out of the command pipeline entirely.
fn checked_id(raw: &str, what: &'static str) -> Result<String, DeepLinkError> {
    let valid = !raw.is_empty()
        && raw.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '+'))
        && raw != "."
        && raw != "..";
    if valid {
        Ok(raw.to_string())
    } else {
        Err(DeepLinkError::InvalidArgument("play".into(), what))
    }
}

impl fmt::Display for DeepLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeepLink::Play { video_id, playlist_id } => {
                f.write_str(&DeepLink::play_url(video_id, playlist_id.as_deref()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::{Command, NavigateTarget};

    #[test]
    fn parses_play_with_and_without_a_playlist() {
        assert_eq!(
            DeepLink::parse("ytmd://play/dQw4w9WgXcQ").unwrap(),
            DeepLink::Play { video_id: "dQw4w9WgXcQ".into(), playlist_id: None }
        );
        assert_eq!(
            DeepLink::parse("ytmd://play/dQw4w9WgXcQ/PL123").unwrap(),
            DeepLink::Play { video_id: "dQw4w9WgXcQ".into(), playlist_id: Some("PL123".into()) }
        );
    }

    #[test]
    fn overlong_links_are_rejected_before_parsing() {
        let long = format!("ytmd://play/{}", "a".repeat(MAX_DEEP_LINK_LENGTH));
        assert!(matches!(DeepLink::parse(&long), Err(DeepLinkError::TooLong)));
        let ok = format!("ytmd://play/{}", "a".repeat(MAX_DEEP_LINK_LENGTH - 12));
        assert!(DeepLink::parse(&ok).is_ok());
    }

    #[test]
    fn ignores_trailing_slash_query_and_fragment() {
        assert_eq!(
            DeepLink::parse("ytmd://play/abc/PL1/?utm=1#t=5").unwrap(),
            DeepLink::Play { video_id: "abc".into(), playlist_id: Some("PL1".into()) }
        );
        assert_eq!(
            DeepLink::parse("ytmd://play/abc/").unwrap(),
            DeepLink::Play { video_id: "abc".into(), playlist_id: None }
        );
    }

    #[test]
    fn hostile_ids_are_refused() {
        for hostile in [
            "ytmd://play/%00",
            "ytmd://play/a%2Fb",
            "ytmd://play/..",
            "ytmd://play/a/b%00",
            "ytmd://play/$(rm -rf /)",
            "ytmd://play/a b",
            "ytmd://play/a/../../etc/passwd",
            "ytmd://play/\u{1F600}",
            "ytmd://play/a;id",
        ] {
            assert!(
                matches!(DeepLink::parse(hostile), Err(DeepLinkError::InvalidArgument(..))),
                "{hostile} should be refused"
            );
        }
        // Real ids still parse.
        for valid in ["dQw4w9WgXcQ", "PLabc-123_x", "OLAK5uy_k+1", "RDAMVMabc.def"] {
            assert!(DeepLink::parse(&format!("ytmd://play/{valid}")).is_ok(), "{valid}");
        }
    }

    #[test]
    fn rejects_other_schemes_and_unknown_routes() {
        assert!(matches!(
            DeepLink::parse("https://music.youtube.com/"),
            Err(DeepLinkError::NotOurScheme(_))
        ));
        assert_eq!(
            DeepLink::parse("ytmd://queue/abc"),
            Err(DeepLinkError::UnknownRoute("queue".into()))
        );
        assert_eq!(
            DeepLink::parse("ytmd://play/"),
            Err(DeepLinkError::MissingArgument("play".into(), "video id"))
        );
    }

    #[test]
    fn turns_into_a_navigate_command() {
        let link = DeepLink::parse("ytmd://play/abc/PL1").unwrap();
        assert_eq!(
            link.to_command(),
            Command::Navigate(NavigateTarget {
                video_id: "abc".into(),
                playlist_id: Some("PL1".into()),
                as_video: false
            })
        );
    }

    #[test]
    fn builds_discord_play_urls_and_round_trips() {
        assert_eq!(DeepLink::play_url("abc", None), "ytmd://play/abc");
        assert_eq!(DeepLink::play_url("abc", Some("")), "ytmd://play/abc");
        assert_eq!(DeepLink::play_url("abc", Some("PL1")), "ytmd://play/abc/PL1");
        let link = DeepLink::parse(&DeepLink::play_url("abc", Some("PL1"))).unwrap();
        assert_eq!(link.to_string(), "ytmd://play/abc/PL1");
    }
}
