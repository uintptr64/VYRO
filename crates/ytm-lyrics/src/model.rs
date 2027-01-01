//! The lyric documents and the lookup every renderer uses.
//!
//! YouTube Music's anonymous browse response yields either **timed** lyrics (lines carrying a
//! `cueRange`) or **plain** lyrics (lines only). The original assumed timed lines always
//! existed: it read `cueRange.startTimeMilliseconds` unconditionally, so a plain response
//! produced `NaN` start and end attributes and no line ever highlighted. Both shapes are
//! modelled here, as an enum, because a track can legitimately have only one of them.
//!
//! The lookup is a pure function of `(lyrics, position)` — no DOM, no state — so a webview, a
//! native renderer and the tests all get the same answer for the same millisecond.

use serde::{Deserialize, Serialize};

/// One line of timed lyrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricLine {
    /// Line text, exactly as YouTube Music provided it.
    pub text: String,
    /// Start offset in milliseconds.
    pub start_ms: u64,
    /// End offset in milliseconds. May be before `start_ms` in malformed payloads.
    pub end_ms: u64,
}

/// Timed lyrics for one track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedLyrics {
    /// Video id (or browse id when only the lyrics id is known) these lyrics belong to.
    pub video_id: String,
    /// Attribution line ("source message"); `None` when YouTube Music sent none.
    pub source: Option<String>,
    /// Lines in playback order.
    pub lines: Vec<LyricLine>,
}

impl TimedLyrics {
    /// The index of the line that should be highlighted at `position_ms`.
    ///
    /// Matches the original progress hook exactly (spec §11.10): a line is active while
    /// `start_ms <= position_ms < end_ms`. Gaps between lines, the moment a line ends, and
    /// positions after the last line therefore have no active line. Lines are assumed sorted;
    /// call [`TimedLyrics::normalise`] after parsing to guarantee that.
    pub fn active_index(&self, position_ms: u64) -> Option<usize> {
        self.lines.iter().position(|line| line.start_ms <= position_ms && position_ms < line.end_ms)
    }

    /// The line that should be highlighted at `position_ms`.
    pub fn active_line(&self, position_ms: u64) -> Option<&LyricLine> {
        self.active_index(position_ms).and_then(|index| self.lines.get(index))
    }

    /// Sorts the lines by start offset and drops empty lines and duplicate start times.
    ///
    /// YouTube Music occasionally returns out-of-order or empty lines; the original rendered
    /// them as-is, which made the highlight jump backwards.
    pub fn normalise(&mut self) {
        self.lines.retain(|line| !line.text.trim().is_empty());
        self.lines.sort_by_key(|line| line.start_ms);
        self.lines.dedup_by_key(|line| line.start_ms);
    }
}

/// Plain (untimed) lyrics for one track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainLyrics {
    /// Video id these lyrics belong to.
    pub video_id: String,
    /// Attribution line ("source message"); `None` when YouTube Music sent none.
    pub source: Option<String>,
    /// Lines in reading order.
    pub lines: Vec<String>,
}

impl PlainLyrics {
    /// How many non-empty lines there are.
    pub fn len(&self) -> usize {
        self.lines.iter().filter(|line| !line.trim().is_empty()).count()
    }

    /// Whether there is nothing to show.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What YouTube Music returned for one lyrics browse id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lyrics {
    /// Lyrics with per-line timing information.
    Timed(TimedLyrics),
    /// Lyrics with no timing; the whole text is shown at once.
    Plain(PlainLyrics),
}

impl Lyrics {
    /// The video id the document was fetched for.
    pub fn video_id(&self) -> &str {
        match self {
            Lyrics::Timed(timed) => &timed.video_id,
            Lyrics::Plain(plain) => &plain.video_id,
        }
    }

    /// The attribution line, if any.
    pub fn source(&self) -> Option<&str> {
        match self {
            Lyrics::Timed(timed) => timed.source.as_deref(),
            Lyrics::Plain(plain) => plain.source.as_deref(),
        }
    }

    /// Whether this document has timing information.
    pub const fn is_timed(&self) -> bool {
        matches!(self, Lyrics::Timed(_))
    }

    /// The line to highlight at `position_ms`, or `None` for plain lyrics.
    ///
    /// This is the pure function the UI should call on every progress event: a plain document
    /// has no active line, because highlighting one line of static text would be a lie.
    pub fn active_line(&self, position_ms: u64) -> Option<&LyricLine> {
        match self {
            Lyrics::Timed(timed) => timed.active_line(position_ms),
            Lyrics::Plain(_) => None,
        }
    }

    /// The active line's index, or `None` for plain lyrics.
    pub fn active_index(&self, position_ms: u64) -> Option<usize> {
        match self {
            Lyrics::Timed(timed) => timed.active_index(position_ms),
            Lyrics::Plain(_) => None,
        }
    }

    /// The timed document, when this is one.
    pub fn as_timed(&self) -> Option<&TimedLyrics> {
        match self {
            Lyrics::Timed(timed) => Some(timed),
            Lyrics::Plain(_) => None,
        }
    }

    /// The plain document, when this is one.
    pub fn as_plain(&self) -> Option<&PlainLyrics> {
        match self {
            Lyrics::Timed(_) => None,
            Lyrics::Plain(plain) => Some(plain),
        }
    }

    /// A short, human-readable kind, for logs.
    pub const fn kind(&self) -> &'static str {
        match self {
            Lyrics::Timed(_) => "timed",
            Lyrics::Plain(_) => "plain",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lyrics() -> TimedLyrics {
        TimedLyrics {
            video_id: "abc".into(),
            source: Some("Source".into()),
            lines: vec![
                LyricLine { text: "one".into(), start_ms: 0, end_ms: 1000 },
                LyricLine { text: "two".into(), start_ms: 1000, end_ms: 2000 },
                LyricLine { text: "three".into(), start_ms: 2500, end_ms: 3000 },
            ],
        }
    }

    #[test]
    fn active_line_follows_the_position() {
        let lyrics = lyrics();
        assert_eq!(lyrics.active_line(0).map(|l| l.text.as_str()), Some("one"));
        assert_eq!(lyrics.active_line(999).map(|l| l.text.as_str()), Some("one"));
        assert_eq!(lyrics.active_line(1000).map(|l| l.text.as_str()), Some("two"));
        assert_eq!(lyrics.active_line(1999).map(|l| l.text.as_str()), Some("two"));
        assert_eq!(lyrics.active_line(2500).map(|l| l.text.as_str()), Some("three"));
        assert_eq!(lyrics.active_line(2999).map(|l| l.text.as_str()), Some("three"));
        assert_eq!(lyrics.active_line(3000), None, "a line is not active at its end time");
        assert_eq!(lyrics.active_index(1000), Some(1));
    }

    #[test]
    fn f207_gaps_and_the_end_of_the_last_line_have_no_active_line() {
        let lyrics = lyrics();
        assert_eq!(lyrics.active_line(2000), None, "gap between line two and three");
        assert_eq!(lyrics.active_line(2400), None, "still inside the gap");
        assert_eq!(lyrics.active_line(9999), None, "past the last line");
        assert_eq!(lyrics.active_index(2400), None);
        // A malformed line whose end is before its start is never active.
        let malformed = TimedLyrics {
            lines: vec![LyricLine { text: "bad".into(), start_ms: 100, end_ms: 50 }],
            ..Default::default()
        };
        assert_eq!(malformed.active_line(100), None);
    }

    #[test]
    fn active_line_is_none_before_the_first_line_and_when_empty() {
        let mut lyrics = lyrics();
        lyrics.lines[0].start_ms = 500;
        assert_eq!(lyrics.active_line(100), None);
        assert_eq!(TimedLyrics::default().active_line(0), None);
    }

    #[test]
    fn normalise_sorts_and_drops_empty_and_duplicate_lines() {
        let mut lyrics = TimedLyrics {
            lines: vec![
                LyricLine { text: "  ".into(), start_ms: 10, end_ms: 20 },
                LyricLine { text: "b".into(), start_ms: 200, end_ms: 300 },
                LyricLine { text: "a".into(), start_ms: 100, end_ms: 150 },
                LyricLine { text: "a-dup".into(), start_ms: 100, end_ms: 160 },
            ],
            ..Default::default()
        };
        lyrics.normalise();
        assert_eq!(lyrics.lines.len(), 2);
        assert_eq!(lyrics.lines[0].start_ms, 100);
        assert_eq!(lyrics.lines[1].start_ms, 200);
        // The highlight no longer jumps backwards.
        assert_eq!(lyrics.active_line(149).map(|l| l.text.as_str()), Some("a"));
    }

    #[test]
    fn document_round_trips_through_json() {
        let document = Lyrics::Timed(lyrics());
        let json = serde_json::to_string(&document).unwrap();
        let back: Lyrics = serde_json::from_str(&json).unwrap();
        assert_eq!(back, document);
    }

    #[test]
    fn plain_lyrics_have_no_active_line() {
        let document = Lyrics::Plain(PlainLyrics {
            video_id: "abc".into(),
            source: Some("Source: Musixmatch".into()),
            lines: vec!["one".into(), "two".into(), "   ".into()],
        });
        assert!(!document.is_timed());
        assert_eq!(document.active_line(1500), None);
        assert_eq!(document.active_index(1500), None);
        assert_eq!(document.as_plain().map(PlainLyrics::len), Some(2));
        assert_eq!(document.kind(), "plain");
        assert_eq!(document.source(), Some("Source: Musixmatch"));
        assert_eq!(document.video_id(), "abc");
    }

    #[test]
    fn timed_lyrics_report_their_kind_and_source() {
        let document = Lyrics::Timed(lyrics());
        assert!(document.is_timed());
        assert_eq!(document.kind(), "timed");
        assert_eq!(document.active_index(1000), Some(1));
        assert_eq!(document.as_timed().map(|timed| timed.lines.len()), Some(3));
        assert_eq!(document.video_id(), "abc");
    }

    #[test]
    fn plain_json_round_trips_too() {
        let document = Lyrics::Plain(PlainLyrics {
            video_id: "v".into(),
            source: None,
            lines: vec!["a".into()],
        });
        let json = serde_json::to_string(&document).unwrap();
        assert_eq!(serde_json::from_str::<Lyrics>(&json).unwrap(), document);
    }
}
