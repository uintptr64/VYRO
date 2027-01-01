//! Turning YouTube Music's browse payload into [`Lyrics`] (F205).
//!
//! The path the original read, and the only one this module reads:
//!
//! ```text
//! contents.elementRenderer.newElement.type.componentType.model.timedLyricsModel.lyricsData
//!     ├── timedLyricsData: [ { lyricLine, cueRange: { startTimeMilliseconds, endTimeMilliseconds } } ]
//!     └── sourceMessage:   "Source: Musixmatch"
//! ```
//!
//! What the original got wrong, and what this parser does instead:
//!
//! * **No `cueRange`.** A plain-lyrics response has lines without `cueRange` (and usually
//!   `staticLayout: true`). The original wrote `parseInt(undefined)` into the DOM, so every
//!   line carried `data-start-ms="NaN"` and none ever highlighted. Here a response whose lines
//!   have no usable timing becomes [`Lyrics::Plain`], and one with timing becomes
//!   [`Lyrics::Timed`]. A timing value may arrive as a JSON number *or* as a string
//!   (`parseInt` accepted both, so the payload clearly does too); both are handled.
//! * **A message instead of lyrics.** When a track has no lyrics, the same envelope carries a
//!   `musicMessageModel` with text `Lyrics not available at this time.`. The original fell into
//!   its `json.contents.elementRenderer` branch and threw on the missing model, caught by the
//!   bare `catch {}` — the user saw nothing either way. Here it is a clean `Ok(None)`.
//! * **No envelope at all.** `Ok(None)` as well: "this track has no lyrics" is not an error.
//! * **A broken envelope.** An `elementRenderer` whose shape is not recognised, or JSON that is
//!   not an object, is [`ParseError`]. Also `Malformed` when a line's `lyricLine` is not a
//!   string. Nothing panics, and no partial document is returned, so the caller never has to
//!   decide whether half a document is usable.

use serde_json::Value;

use crate::model::{LyricLine, Lyrics, PlainLyrics, TimedLyrics};

/// Maximum number of lyric lines accepted from one response.
pub const MAX_LYRICS_LINES: usize = 1000;
/// Maximum UTF-8 bytes accepted for one lyric line.
pub const MAX_LYRIC_LINE_BYTES: usize = 4096;
/// Maximum UTF-8 bytes accepted for the attribution/source line.
pub const MAX_LYRICS_SOURCE_BYTES: usize = 512;

/// Why a browse payload could not be turned into lyrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// The payload is not a JSON object.
    NotAnObject,
    /// `contents.elementRenderer` exists but has none of the shapes this app knows.
    UnrecognisedEnvelope,
    /// A lyric line was not an object or its `lyricLine` was not a string.
    BadLine(usize),
    /// The body was valid JSON but not valid UTF-8 text we could read.
    BadJson(String),
    /// The lyrics document exceeded the line, line-length or source cap.
    TooLarge,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::NotAnObject => f.write_str("the response body is not a JSON object"),
            ParseError::UnrecognisedEnvelope => {
                f.write_str("the lyrics envelope has an unrecognised shape")
            }
            ParseError::BadLine(index) => write!(f, "lyric line {index} is malformed"),
            ParseError::BadJson(reason) => write!(f, "the response body is not JSON: {reason}"),
            ParseError::TooLarge => f.write_str("the lyrics document exceeds the size limit"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses a browse response body.
///
/// Returns `Ok(None)` when YouTube Music says the track has no lyrics, and `Err` only when the
/// payload is broken.
pub fn from_browse_response(video_id: &str, body: &[u8]) -> Result<Option<Lyrics>, ParseError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| ParseError::BadJson(error.to_string()))?;
    from_json(video_id, &value)
}

/// Parses an already-decoded browse response.
pub fn from_json(video_id: &str, value: &Value) -> Result<Option<Lyrics>, ParseError> {
    if !value.is_object() {
        return Err(ParseError::NotAnObject);
    }
    let Some(element) = value.get("contents").and_then(|contents| contents.get("elementRenderer"))
    else {
        // The original treated a missing envelope as "no lyrics" (`currentTimedLyrics = null`).
        return Ok(None);
    };
    let model = element
        .get("newElement")
        .and_then(|element| element.get("type"))
        .and_then(|kind| kind.get("componentType"))
        .and_then(|component| component.get("model"));
    let Some(model) = model else {
        return Err(ParseError::UnrecognisedEnvelope);
    };
    // "Lyrics not available at this time." lives in `musicMessageModel`.
    if model.get("musicMessageModel").is_some() && model.get("timedLyricsModel").is_none() {
        return Ok(None);
    }
    let Some(lyrics_data) = model.get("timedLyricsModel").and_then(|timed| timed.get("lyricsData"))
    else {
        return Err(ParseError::UnrecognisedEnvelope);
    };
    let source = lyrics_data
        .get("sourceMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(|source| {
            if source.len() > MAX_LYRICS_SOURCE_BYTES {
                Err(ParseError::TooLarge)
            } else {
                Ok(source.to_owned())
            }
        })
        .transpose()?;
    let Some(lines) = lyrics_data.get("timedLyricsData").and_then(Value::as_array) else {
        // A lyrics payload with no line array is an empty document, not a broken one.
        return Ok(Some(Lyrics::Plain(PlainLyrics {
            video_id: video_id.to_owned(),
            source,
            lines: Vec::new(),
        })));
    };

    if lines.len() > MAX_LYRICS_LINES {
        return Err(ParseError::TooLarge);
    }
    let mut timed = Vec::with_capacity(lines.len());
    let mut plain = Vec::with_capacity(lines.len());
    let mut any_timing = false;
    for (index, line) in lines.iter().enumerate() {
        let text =
            line.get("lyricLine").and_then(Value::as_str).ok_or(ParseError::BadLine(index))?;
        if text.len() > MAX_LYRIC_LINE_BYTES {
            return Err(ParseError::TooLarge);
        }
        let text = text.to_owned();
        match line.get("cueRange").and_then(timing_of) {
            Some((start_ms, end_ms)) => {
                any_timing = true;
                timed.push((text, start_ms, end_ms));
            }
            None => plain.push(text),
        }
    }

    if !any_timing {
        return Ok(Some(Lyrics::Plain(PlainLyrics {
            video_id: video_id.to_owned(),
            source,
            lines: plain,
        })));
    }

    // A mixed payload (some lines timed, some not) keeps every line: the untimed ones are
    // anchored at the end of the previous line so the text is not lost, and `normalise` gives
    // them a stable order. `TimedLyrics` has no way to say "this line has no time", and losing
    // a line of a song is worse than showing it half a second early.
    let mut lines = Vec::with_capacity(timed.len() + plain.len());
    for (text, start_ms, end_ms) in timed {
        lines.push(LyricLine { text, start_ms, end_ms });
    }
    let mut anchor = lines.iter().map(|line| line.end_ms).max().unwrap_or(0);
    for text in plain {
        lines.push(LyricLine { text, start_ms: anchor, end_ms: anchor });
        anchor = anchor.max(anchor);
    }
    let mut document = TimedLyrics { video_id: video_id.to_owned(), source, lines };
    document.normalise();
    Ok(Some(Lyrics::Timed(document)))
}

/// Reads `cueRange.{startTimeMilliseconds,endTimeMilliseconds}` from a line.
///
/// Both numbers and numeric strings are accepted, and a missing or negative end falls back to
/// the start so a malformed range still yields a usable line.
fn timing_of(cue_range: &Value) -> Option<(u64, u64)> {
    if !cue_range.is_object() {
        return None;
    }
    let start = milliseconds(cue_range.get("startTimeMilliseconds"))?;
    let end = milliseconds(cue_range.get("endTimeMilliseconds")).unwrap_or(start).max(start);
    Some((start, end))
}

/// One millisecond value, as a JSON integer, an unsigned integer, a float or a numeric string.
///
/// The original used `parseInt`, which truncates a float and parses a leading integer out of a
/// string; that is this function's contract too, minus the `NaN`.
fn milliseconds(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    if let Some(number) = value.as_i64() {
        return u64::try_from(number).ok();
    }
    if let Some(number) = value.as_f64() {
        return (number.is_finite() && number >= 0.0).then_some(number as u64);
    }
    let text = value.as_str()?.trim();
    // `parseInt("1234.5")` is 1234; `parseInt(" 12 ms")` is 12.
    let digits: String =
        text.chars().skip_while(|c| c.is_whitespace()).take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn envelope(model: Value) -> Value {
        json!({
            "contents": {
                "elementRenderer": {
                    "newElement": {
                        "type": { "componentType": { "model": model } }
                    }
                }
            }
        })
    }

    fn timed_model() -> Value {
        json!({
            "timedLyricsModel": {
                "lyricsData": {
                    "timedLyricsData": [
                        { "lyricLine": "first", "cueRange": { "startTimeMilliseconds": 0, "endTimeMilliseconds": 1500 } },
                        { "lyricLine": "second", "cueRange": { "startTimeMilliseconds": 1500, "endTimeMilliseconds": 3000 } }
                    ],
                    "sourceMessage": "Source: Musixmatch"
                }
            }
        })
    }

    #[test]
    fn a_timed_payload_becomes_a_timed_document() {
        let parsed = from_json("vid1", &envelope(timed_model())).expect("parses").expect("lyrics");
        let Lyrics::Timed(timed) = &parsed else { panic!("expected timed, got {parsed:?}") };
        assert_eq!(timed.video_id, "vid1");
        assert_eq!(timed.source.as_deref(), Some("Source: Musixmatch"));
        assert_eq!(timed.lines.len(), 2);
        assert_eq!(timed.lines[0].text, "first");
        assert_eq!(timed.lines[0].start_ms, 0);
        assert_eq!(timed.lines[0].end_ms, 1500);
        assert_eq!(timed.active_index(1600), Some(1));
    }

    #[test]
    fn a_payload_without_cue_ranges_becomes_plain_lyrics() {
        let model = json!({
            "timedLyricsModel": {
                "lyricsData": {
                    "timedLyricsData": [
                        { "lyricLine": "one" },
                        { "lyricLine": "two" }
                    ],
                    "sourceMessage": "Source: LyricFind",
                    "staticLayout": true
                }
            }
        });
        let parsed = from_json("vid2", &envelope(model)).expect("parses").expect("lyrics");
        let Lyrics::Plain(plain) = &parsed else { panic!("expected plain, got {parsed:?}") };
        assert_eq!(plain.lines, vec!["one".to_owned(), "two".to_owned()]);
        assert_eq!(plain.source.as_deref(), Some("Source: LyricFind"));
        assert_eq!(parsed.active_line(10_000), None);
    }

    #[test]
    fn a_lyrics_unavailable_message_is_not_an_error() {
        let model =
            json!({ "musicMessageModel": { "text": "Lyrics not available at this time." } });
        assert_eq!(from_json("vid3", &envelope(model)), Ok(None));
    }

    #[test]
    fn a_missing_envelope_means_no_lyrics() {
        assert_eq!(from_json("vid4", &json!({ "contents": {} })), Ok(None));
        assert_eq!(from_json("vid4", &json!({})), Ok(None));
    }

    #[test]
    fn a_broken_envelope_is_an_error() {
        let model = json!({ "somethingElse": {} });
        assert_eq!(from_json("vid5", &envelope(model)), Err(ParseError::UnrecognisedEnvelope));
        assert_eq!(from_json("vid5", &json!([])), Err(ParseError::NotAnObject));
        assert!(matches!(from_browse_response("vid5", b"{not json"), Err(ParseError::BadJson(_))));
    }

    #[test]
    fn a_line_without_text_is_an_error_not_a_blank_line() {
        let model = json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [{ "cueRange": { "startTimeMilliseconds": 0, "endTimeMilliseconds": 1 } }]
            }}
        });
        assert_eq!(from_json("vid6", &envelope(model)), Err(ParseError::BadLine(0)));
    }

    #[test]
    fn oversized_lyrics_payloads_are_rejected_before_rendering() {
        let lines: Vec<Value> =
            (0..2000).map(|index| json!({ "lyricLine": format!("line {index}") })).collect();
        let too_many = envelope(json!({
            "timedLyricsModel": { "lyricsData": { "timedLyricsData": lines } }
        }));
        assert!(matches!(from_json("vid-big", &too_many), Err(ParseError::TooLarge)));

        let long_line = envelope(json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [{ "lyricLine": "x".repeat(5000) }]
            }}
        }));
        assert!(matches!(from_json("vid-long", &long_line), Err(ParseError::TooLarge)));

        let long_source = envelope(json!({
            "timedLyricsModel": { "lyricsData": {
                "sourceMessage": "s".repeat(600),
                "timedLyricsData": [{ "lyricLine": "ok" }]
            }}
        }));
        assert!(matches!(from_json("vid-source", &long_source), Err(ParseError::TooLarge)));
    }

    #[test]
    fn realistic_long_lyrics_are_accepted() {
        let lines: Vec<Value> = (0..400)
            .map(|index| {
                json!({
                    "lyricLine": format!("Line {index} {}", "word ".repeat(80)),
                    "cueRange": { "startTimeMilliseconds": index * 1000, "endTimeMilliseconds": index * 1000 + 900 }
                })
            })
            .collect();
        let source = format!("Lyrics source: {}", "provider ".repeat(20)).trim().to_string();
        let payload = envelope(json!({
            "timedLyricsModel": { "lyricsData": {
                "sourceMessage": source,
                "timedLyricsData": lines
            }}
        }));
        let lyrics = from_json("vid-realistic", &payload).unwrap().unwrap();
        let Lyrics::Timed(timed) = lyrics else { panic!("expected timed lyrics") };
        assert_eq!(timed.lines.len(), 400);
        assert_eq!(timed.source.as_deref(), Some(source.as_str()));
    }

    #[test]
    fn numeric_strings_and_floats_are_accepted_like_parse_int() {
        let model = json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [
                    { "lyricLine": "a", "cueRange": { "startTimeMilliseconds": "1200", "endTimeMilliseconds": "2400" } },
                    { "lyricLine": "b", "cueRange": { "startTimeMilliseconds": 2400.9, "endTimeMilliseconds": 3000.4 } }
                ]
            }}
        });
        let parsed = from_json("vid7", &envelope(model)).expect("parses").expect("lyrics");
        let timed = parsed.as_timed().expect("timed");
        assert_eq!(timed.lines[0].start_ms, 1200);
        assert_eq!(timed.lines[0].end_ms, 2400);
        assert_eq!(timed.lines[1].start_ms, 2400);
        assert_eq!(timed.lines[1].end_ms, 3000);
    }

    #[test]
    fn a_missing_or_backwards_end_time_still_yields_a_usable_line() {
        let model = json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [
                    { "lyricLine": "a", "cueRange": { "startTimeMilliseconds": 500 } },
                    { "lyricLine": "b", "cueRange": { "startTimeMilliseconds": 900, "endTimeMilliseconds": 400 } }
                ]
            }}
        });
        let timed = from_json("vid8", &envelope(model)).expect("parses").expect("lyrics");
        let timed = timed.as_timed().expect("timed");
        assert_eq!(timed.lines[0].end_ms, 500);
        assert_eq!(timed.lines[1].end_ms, 900, "a backwards end is clamped to the start");
    }

    #[test]
    fn a_mixed_payload_keeps_every_line() {
        let model = json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [
                    { "lyricLine": "timed", "cueRange": { "startTimeMilliseconds": 0, "endTimeMilliseconds": 1000 } },
                    { "lyricLine": "untimed" }
                ]
            }}
        });
        let parsed = from_json("vid9", &envelope(model)).expect("parses").expect("lyrics");
        let timed = parsed.as_timed().expect("timed");
        assert_eq!(timed.lines.len(), 2);
        assert_eq!(timed.lines[1].text, "untimed");
        assert_eq!(timed.lines[1].start_ms, 1000);
    }

    #[test]
    fn an_empty_line_array_is_an_empty_plain_document() {
        let model = json!({ "timedLyricsModel": { "lyricsData": { "timedLyricsData": [] } } });
        let parsed = from_json("vid10", &envelope(model)).expect("parses").expect("lyrics");
        assert!(matches!(parsed, Lyrics::Plain(ref plain) if plain.is_empty()));
    }

    #[test]
    fn a_blank_source_message_becomes_none() {
        let model = json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [{ "lyricLine": "a" }],
                "sourceMessage": "   "
            }}
        });
        let parsed = from_json("vid11", &envelope(model)).expect("parses").expect("lyrics");
        assert_eq!(parsed.source(), None);
    }

    #[test]
    fn negative_timings_are_ignored_rather_than_wrapping() {
        let model = json!({
            "timedLyricsModel": { "lyricsData": {
                "timedLyricsData": [
                    { "lyricLine": "a", "cueRange": { "startTimeMilliseconds": -5, "endTimeMilliseconds": 100 } },
                    { "lyricLine": "b", "cueRange": { "startTimeMilliseconds": 100, "endTimeMilliseconds": 200 } }
                ]
            }}
        });
        let parsed = from_json("vid12", &envelope(model)).expect("parses").expect("lyrics");
        let timed = parsed.as_timed().expect("the one valid line makes this timed");
        assert_eq!(timed.lines.len(), 2, "the invalid line is kept as untimed text");
        // Sorted by start: the timed line comes first, the untimed one is anchored at its end.
        assert_eq!(timed.lines[0].text, "b");
        assert_eq!(timed.lines[0].start_ms, 100);
        assert_eq!(timed.lines[1].text, "a");
        assert_eq!(timed.lines[1].start_ms, 200, "anchored after the timed line");
    }
}
