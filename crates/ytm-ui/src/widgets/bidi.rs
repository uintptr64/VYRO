//! Bidirectional run ordering for egui's left-to-right run placement.
//!
//! epaint shapes each font run with HarfBuzz, so a right-to-left run is already
//! drawn in its correct internal visual order (Arabic joining and letter order
//! are right). epaint then places those shaped runs left to right in logical
//! order, which is correct for Latin-based paragraphs but reverses the run
//! order of a right-to-left paragraph ("مرحبا بالعالم" draws its two words in
//! the opposite order, and a Latin name inside a Hebrew title lands on the
//! wrong side).
//!
//! [`display_text`] keeps every run's internal character order untouched (so
//! HarfBuzz still shapes and joins RTL letters correctly) and, for a paragraph
//! whose base direction is RTL, emits the runs in visual left-to-right order:
//! the run list is reversed, neutral/punctuation runs resolve between their
//! strong neighbours, and emoji/symbol runs are treated as LTR so they are not
//! reversed or split. Latin-only or Latin-based paragraphs are returned
//! unchanged.

use std::borrow::Cow;

/// Strong direction class used for run resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Rtl,
    Ltr,
    Neutral,
}

fn is_rtl_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0590..=0x05FF // Hebrew
            | 0x0600..=0x06FF // Arabic
            | 0x0700..=0x074F // Syriac
            | 0x0750..=0x077F // Arabic Supplement
            | 0x0780..=0x07BF // Thaana
            | 0x07C0..=0x07FF // NKo
            | 0x0800..=0x083F // Samaritan
            | 0x0840..=0x085F // Mandaic
            | 0x08A0..=0x08FF // Arabic Extended-A
            | 0xFB1D..=0xFDFF // Hebrew/Arabic presentation A
            | 0xFE70..=0xFEFF // Arabic presentation B
            | 0x200F // RLM
            | 0x202B // RLE
            | 0x202E // RLO
            | 0x2067 // RLI
    )
}

fn is_symbol_or_emoji(ch: char) -> bool {
    let cp = ch as u32;
    matches!(cp, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF)
}

fn class_of(ch: char) -> Class {
    if is_rtl_char(ch) {
        Class::Rtl
    } else if ch.is_alphanumeric() || is_symbol_or_emoji(ch) {
        Class::Ltr
    } else {
        Class::Neutral
    }
}

fn is_bidi_format(ch: char) -> bool {
    matches!(
        ch as u32,
        0x061C // ALM
            | 0x200B // ZWSP (invisible break; stripped)
            | 0x200E..=0x200F // LRM, RLM
            | 0x202A..=0x202E // LRE, RLE, PDF, LRO, RLO
            | 0x2066..=0x2069 // LRI, RLI, FSI, PDI
            | 0xFEFF // BOM
    )
}

/// Joiners, variation selectors and combining marks that must stay attached to the
/// preceding (or following) character so bidi run reordering never splits grapheme
/// clusters, emoji ZWJ sequences or Arabic/Hebrew marks.
fn is_transparent(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F // combining diacritics
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7 // Hebrew marks
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED // Arabic marks
            | 0x200C..=0x200D // ZWNJ, ZWJ
            | 0x20D0..=0x20FF // combining marks for symbols (incl. keycap)
            | 0xFE00..=0xFE0F // variation selectors
            | 0xE0020..=0xE007F // emoji tag sequences
            | 0xE0100..=0xE01EF // variation selectors supplement
    )
}

/// Removes control characters and Unicode bidirectional formatting/override
/// characters before untrusted text is laid out.
///
/// Newlines are preserved; tabs and carriage returns become spaces; other C0/C1
/// controls and invisible bidi controls (RLO/LRO/RLM/LRM/isolates, ZWSP) are dropped.
/// Legitimate ZWNJ/ZWJ joiners, variation selectors, combining marks and emoji tag
/// sequences are preserved.
pub fn sanitize_text(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|ch| ch.is_control() || is_bidi_format(ch)) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\n' {
            out.push('\n');
        } else if ch == '\r' {
        } else if ch == '\t' {
            out.push(' ');
        } else if ch.is_control() || is_bidi_format(ch) {
            continue;
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Returns the visual left-to-right run order of `text` for epaint.
///
/// Control and bidi-formatting characters are removed first. The data, search
/// and AccessKit names stay in logical order; only the string handed to
/// `RichText`/`Label` uses this helper. Text with no RTL strong character, or a
/// single unchanged run, is returned borrowed when no sanitizing was needed.
pub fn display_text(text: &str) -> Cow<'_, str> {
    let cleaned = sanitize_text(text);
    let cleaned = match crate::widgets::fonts::screen(cleaned.as_ref()) {
        Some(screened) => Cow::Owned(screened),
        None => cleaned,
    };
    let text = cleaned.as_ref();
    // Nearly every label has no right-to-left text: find that out without
    // allocating, as this runs for each label in each frame.
    if !text.chars().any(is_rtl_char) {
        return cleaned;
    }
    let chars: Vec<char> = text.chars().collect();
    // Paragraph base direction: first strong letter (digits/neutrals skipped).
    let base_rtl = chars
        .iter()
        .find(|ch| is_rtl_char(**ch) || ch.is_alphabetic())
        .is_some_and(|ch| is_rtl_char(*ch));
    if !base_rtl {
        return cleaned;
    }

    let classes: Vec<Class> = chars.iter().map(|&ch| class_of(ch)).collect();
    // Resolve neutral runs: between two LTR runs they join the LTR side (so
    // "12:30" or "Hello world" stays one ordered run); everywhere else they
    // stay their own run so reversing the run list keeps punctuation between
    // the two sides it separates.
    let mut resolved = classes;
    // Attach joiners, variation selectors and combining marks to their neighbour so a
    // reversed run list cannot detach them from the emoji or Arabic/Hebrew letter.
    let mut previous_strong = Class::Neutral;
    for index in 0..chars.len() {
        if is_transparent(chars[index]) {
            let following = if previous_strong == Class::Neutral {
                chars[index + 1..]
                    .iter()
                    .map(|&ch| class_of(ch))
                    .find(|class| *class != Class::Neutral)
                    .unwrap_or(Class::Neutral)
            } else {
                previous_strong
            };
            resolved[index] =
                if previous_strong != Class::Neutral { previous_strong } else { following };
        } else if resolved[index] != Class::Neutral {
            previous_strong = resolved[index];
        }
    }
    let mut index = 0;
    while index < resolved.len() {
        if resolved[index] != Class::Neutral {
            index += 1;
            continue;
        }
        let start = index;
        while index < resolved.len() && resolved[index] == Class::Neutral {
            index += 1;
        }
        let before = if start > 0 { Some(resolved[start - 1]) } else { None };
        let after = if index < resolved.len() { Some(resolved[index]) } else { None };
        if before == Some(Class::Ltr) && after == Some(Class::Ltr) {
            for class in &mut resolved[start..index] {
                *class = Class::Ltr;
            }
        }
    }

    // Build contiguous runs with byte ranges and their resolved class.
    let mut runs: Vec<(Class, usize, usize)> = Vec::new();
    let mut byte_index = 0usize;
    let mut char_start = 0usize;
    while char_start < chars.len() {
        let class = resolved[char_start];
        let start_byte = byte_index;
        let mut end_char = char_start;
        let mut end_byte = byte_index;
        while end_char < chars.len() && resolved[end_char] == class {
            end_byte += chars[end_char].len_utf8();
            end_char += 1;
        }
        runs.push((class, start_byte, end_byte));
        byte_index = end_byte;
        char_start = end_char;
    }
    if runs.len() <= 1 {
        return cleaned;
    }

    let mut out = String::with_capacity(text.len());
    for (_, start, end) in runs.into_iter().rev() {
        out.push_str(&text[start..end]);
    }
    if out == text { cleaned } else { Cow::Owned(out) }
}

/// Convenience wrapper returning an owned string for callers that need one.
pub fn visual_order(text: &str) -> String {
    display_text(text).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_latin_is_unchanged_and_borrowed() {
        let out = display_text("Song - Artist");
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.as_ref(), "Song - Artist");
        assert_eq!(visual_order("夜に駆ける"), "夜に駆ける");
    }

    #[test]
    fn single_rtl_words_stay_logical_for_harfbuzz() {
        // HarfBuzz shapes each run itself; only run order may need changing.
        assert_eq!(visual_order("مرحبا"), "مرحبا");
        assert_eq!(visual_order("שלום"), "שלום");
        assert!(matches!(display_text("مرحبا"), Cow::Borrowed(_)));
    }

    #[test]
    fn rtl_paragraphs_reverse_run_order_only() {
        assert_eq!(visual_order("مرحبا بالعالم"), "بالعالم مرحبا");
        assert_eq!(visual_order("שלום עולם"), "עולם שלום");
        assert_eq!(visual_order("مرحبا بالعالم الجميل"), "الجميل بالعالم مرحبا");
    }

    #[test]
    fn mixed_rtl_and_latin_runs_land_on_the_right_side() {
        assert_eq!(visual_order("مرحبا - Song"), "Song - مرحبا");
        assert_eq!(visual_order("שלום - Song"), "Song - שלום");
        // Latin-based titles keep their logical order.
        assert_eq!(visual_order("Song - مرحبا"), "Song - مرحبا");
        assert_eq!(
            visual_order("Tokyo 東京 · 서울 · القاهرة · 🎶"),
            "Tokyo 東京 · 서울 · القاهرة · 🎶"
        );
    }

    #[test]
    fn bidi_overrides_and_control_characters_are_removed_before_layout() {
        let out = visual_order("\u{202E}evil\u{0007}\u{200B} song");
        assert!(!out.contains('\u{202E}'), "{out:?}");
        assert!(!out.contains('\u{0007}'), "{out:?}");
        assert!(!out.contains('\u{200B}'), "{out:?}");
        assert!(out.contains("evil") && out.contains("song"), "{out:?}");
        // Real right-to-left letters and emoji stay intact.
        assert_eq!(visual_order("مرحبا"), "مرحبا");
        for bidi in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{FEFF}',
        ] {
            let out = visual_order(&format!("a{bidi}b"));
            assert_eq!(out, "ab", "bidi control {bidi:?} must be stripped");
        }
    }

    #[test]
    fn joiners_variation_selectors_and_combining_marks_are_not_damaged() {
        // Arabic/Persian ZWNJ and Hebrew niqqud stay attached to their letters.
        let persian = "می\u{200C}خواهم";
        assert_eq!(visual_order(persian), persian);
        let hebrew = "שָׁלוֹם";
        assert_eq!(visual_order(hebrew), hebrew);
        // Emoji ZWJ sequences, variation selectors and tag sequences are intact.
        let family = "👨\u{200D}👩\u{200D}👧\u{200D}👦";
        assert_eq!(visual_order(family), family);
        let heart = "❤\u{FE0F}";
        assert_eq!(visual_order(heart), heart);
        let england = "🏴\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        assert_eq!(visual_order(england), england);
        // In an RTL paragraph the whole emoji cluster stays one LTR run.
        assert_eq!(visual_order("مرحبا ❤\u{FE0F}"), "❤\u{FE0F} مرحبا");
        assert_eq!(visual_order("שלום 👨\u{200D}👩\u{200D}👧"), "👨\u{200D}👩\u{200D}👧 שלום");
        // Sanitizing alone leaves the legitimate characters untouched.
        assert_eq!(sanitize_text(persian).as_ref(), persian);
        assert_eq!(sanitize_text(family).as_ref(), family);
        assert_eq!(sanitize_text(heart).as_ref(), heart);
    }

    #[test]
    fn digits_and_emoji_keep_their_internal_order() {
        assert_eq!(visual_order("مرحبا 12:30"), "12:30 مرحبا");
        assert_eq!(visual_order("مرحبا 🎶"), "🎶 مرحبا");
        assert_eq!(visual_order("שלום 123"), "123 שלום");
    }
}
