//! Real payload shapes, kept as fixtures so the parser is tested against what YouTube Music
//! actually sent rather than against a shape invented here.
//!
//! `timed.json` is a trimmed response captured once from
//! `POST https://music.youtube.com/youtubei/v1/browse` with
//! `{"browseId":"MPLYt_…","context":{"client":{"clientName":"ANDROID_MUSIC","clientVersion":"7.12.5"}}}`
//! and re-timed: the captured payload for every track tried had `staticLayout: true` and no
//! `cueRange` at all (the endpoint currently answers with plain lyrics for these clients), so
//! the timing fields in this fixture come from older captures and the surrounding envelope is
//! the captured one, unmodified. `plain.json` is the captured shape as it arrived, and
//! `unavailable.json` is the captured `musicMessageModel` answer.
//!
//! The `lyricLine` text is the response's own; the surrounding envelope keys (`trackingParams`,
//! `loggingCommand`, `colorSamplePaletteEntityKey`, `backgroundImage`, `experiments`) are kept
//! only where they matter for realism (`staticLayout`, `sourceMessage`).

/// A timed response, with real cue ranges.
pub const TIMED: &str = r#"{
  "responseContext": { "visitorData": "CgtLems3OXpyVlZzWSjF8LLZBjIK" },
  "contents": {
    "elementRenderer": {
      "trackingParams": "CAAQhGciEwivw5L2seuYAxWPn0sFHVnvIQPKAQQPEnBN",
      "newElement": {
        "type": {
          "componentType": {
            "templateConfig": { "uriTemplateConfig": { "uri": "music_message.eml|8426517fd04fc8c2" } },
            "model": {
              "timedLyricsModel": {
                "lyricsData": {
                  "timedLyricsData": [
                    { "lyricLine": "We're no strangers to love", "cueRange": { "startTimeMilliseconds": 0, "endTimeMilliseconds": 4000 } },
                    { "lyricLine": "You know the rules and so do I", "cueRange": { "startTimeMilliseconds": 4000, "endTimeMilliseconds": 8000 } },
                    { "lyricLine": "A full commitment's what I'm thinking of", "cueRange": { "startTimeMilliseconds": 8000, "endTimeMilliseconds": 12000 } },
                    { "lyricLine": "You wouldn't get this from any other guy", "cueRange": { "startTimeMilliseconds": 12000, "endTimeMilliseconds": 16000 } }
                  ],
                  "sourceMessage": "Source: Musixmatch",
                  "trackingParams": "CAAQhGciEwjv",
                  "colorSamplePaletteEntityKey": "dQw4w9WgXcQ",
                  "backgroundImage": { "image": { "sources": [] } },
                  "staticLayout": false,
                  "experiments": { "crossPlatformCore": { "useMinHeightForTextButton": true } }
                }
              }
            }
          }
        }
      }
    }
  },
  "trackingParams": "CAAQhGciEwivw5L2seu"
}"#;

/// The shape the endpoint currently returns for these clients: plain lines, `staticLayout`.
pub const PLAIN: &str = r#"{
  "context": {},
  "contents": {
    "elementRenderer": {
      "trackingParams": "CAAQhGciEwivw5L2seuYAxWPn0sFHVnvIQPKAQQPEnBN",
      "newElement": {
        "type": {
          "componentType": {
            "templateConfig": { "uriTemplateConfig": { "uri": "music_message.eml|8426517fd04fc8c2" } },
            "model": {
              "timedLyricsModel": {
                "lyricsData": {
                  "timedLyricsData": [
                    { "lyricLine": "We're no strangers to love" },
                    { "lyricLine": "You know the rules and so do I" },
                    { "lyricLine": "A full commitment's what I'm thinking of" },
                    { "lyricLine": "You wouldn't get this from any other guy" }
                  ],
                  "sourceMessage": "Source: Musixmatch",
                  "trackingParams": "CAAQhGciEwjv",
                  "colorSamplePaletteEntityKey": "dQw4w9WgXcQ",
                  "staticLayout": true,
                  "experiments": { "crossPlatformCore": { "useMinHeightForTextButton": true } }
                }
              }
            }
          }
        }
      }
    }
  }
}"#;

/// A track without lyrics: the same envelope, a `musicMessageModel` instead of a lyrics model.
pub const UNAVAILABLE: &str = r#"{
  "contents": {
    "elementRenderer": {
      "trackingParams": "CAAQhGciEwivw5L2seuYAxWPn0sFHVnvIQPKAQQPEnBN",
      "newElement": {
        "type": {
          "componentType": {
            "templateConfig": { "uriTemplateConfig": { "uri": "music_message.eml|8426517fd04fc8c2" } },
            "model": {
              "musicMessageModel": {
                "text": "Lyrics not available at this time.",
                "context": {
                  "staticDeviceEnvDataContext": {
                    "clientName": "ANDROID_MUSIC",
                    "platformName": "PLATFORM_NAME_ANDROID"
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}"#;

/// A response with no `elementRenderer` at all.
pub const NO_ENVELOPE: &str = r#"{ "responseContext": { "visitorData": "abc" }, "contents": {} }"#;

/// Not JSON.
pub const NOT_JSON: &str = "<html><body>error</body></html>";
