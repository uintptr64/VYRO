//! Drawn fallback covers for playlists and Recaps without a usable picture.
//!
//! Each cover is rasterized once at the requested texture size and cached by
//! [`crate::images::ArtworkStore`], so painting it on later frames costs one
//! textured quad. Recaps get a red gradient with their year or
//! season and a small "Recap" line; other playlists get a simpler gradient
//! with their initials.

use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont, point};
use egui::{Color32, ColorImage};
use std::sync::OnceLock;
use ytm_api::CoverFallback;

fn bold_font() -> &'static FontArc {
    static FONT: OnceLock<FontArc> = OnceLock::new();
    FONT.get_or_init(|| {
        FontArc::try_from_slice(include_bytes!("../../../../assets/fonts/Inter-Bold.ttf"))
            .expect("bundled bold font")
    })
}

/// Text drawn on one cover, decided from the title as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverLines {
    /// Large bold line (year, season/months or initials).
    pub big: String,
    /// Small line above it ("Recap" for recaps).
    pub small: Option<String>,
}

const RECAP_WORDS: &[&str] = &[
    "recap",
    "rückblick",
    "rueckblick",
    "jahresrückblick",
    "zusammenfassung",
    "resumen",
    "resúmen",
    "résumé",
    "riepilogo",
    "retrospectiva",
    "recapitulación",
    "recapitulacion",
    "итоги",
    "пересказ",
    "обзор",
    "podsumowanie",
    "samenvatting",
    "opsummering",
    "oppsummering",
    "sammanfattning",
    "årsrecap",
    "kooste",
    "összefoglaló",
    "összefoglalo",
    "ملخص",
    "リキャップ",
    "ふりかえり",
    "年度总结",
    "年度回顧",
    "回顾",
    "회고",
];

fn is_recap_word(token: &str) -> bool {
    let lower = token.to_lowercase();
    RECAP_WORDS.iter().any(|word| lower.contains(word))
}

/// Splits a recap title into the big label and the recap word from the title.
fn split_recap_title(title: &str) -> (String, Option<String>) {
    let tokens: Vec<&str> = title.split_whitespace().collect();
    if let Some(index) = tokens.iter().position(|token| is_recap_word(token)) {
        let word = tokens[index].trim_matches(|c: char| !c.is_alphanumeric()).to_owned();
        let rest: Vec<&str> =
            tokens.iter().enumerate().filter(|(i, _)| *i != index).map(|(_, t)| *t).collect();
        let main = rest.join(" ");
        let main = if main.trim().is_empty() { title.trim().to_owned() } else { main };
        let small = if word.is_empty() { "Recap".to_owned() } else { word };
        return (main, Some(small));
    }
    (title.trim().to_owned(), None)
}

fn shorten_english_months(text: &str) -> String {
    const MONTHS: [(&str, &str); 12] = [
        ("january", "Jan"),
        ("february", "Feb"),
        ("march", "Mar"),
        ("april", "Apr"),
        ("may", "May"),
        ("june", "Jun"),
        ("july", "Jul"),
        ("august", "Aug"),
        ("september", "Sep"),
        ("october", "Oct"),
        ("november", "Nov"),
        ("december", "Dec"),
    ];
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word.is_empty() {
            return;
        }
        let lower = word.to_lowercase();
        if let Some((_, short)) = MONTHS.iter().find(|(full, _)| *full == lower) {
            out.push_str(short);
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for ch in text.chars() {
        if ch.is_alphabetic() {
            word.push(ch);
        } else {
            flush(&mut word, &mut out);
            out.push(ch);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn year_only(title: &str) -> Option<String> {
    let chars: Vec<char> = title.chars().collect();
    for window in chars.windows(4) {
        if window.iter().all(char::is_ascii_digit) {
            let value: String = window.iter().collect();
            if value.parse::<u32>().is_ok_and(|year| (1900..=2100).contains(&year)) {
                return Some(value);
            }
        }
    }
    for index in 0..chars.len().saturating_sub(2) {
        if matches!(chars[index], '\'' | '’')
            && chars[index + 1].is_ascii_digit()
            && chars[index + 2].is_ascii_digit()
        {
            return Some(format!("20{}{}", chars[index + 1], chars[index + 2]));
        }
    }
    None
}

fn initials(title: &str) -> String {
    const STOP: &[&str] =
        &["the", "a", "an", "of", "and", "for", "to", "in", "my", "your", "our", "with"];
    let words: Vec<&str> =
        title.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect();
    let meaningful: Vec<&str> = words
        .iter()
        .copied()
        .filter(|word| !STOP.contains(&word.to_lowercase().as_str()))
        .collect();
    let source = if meaningful.is_empty() { &words } else { &meaningful };
    let mut out = String::new();
    if source.len() >= 2 {
        for word in source.iter().take(2) {
            if let Some(ch) = word.chars().next() {
                out.extend(ch.to_uppercase());
            }
        }
    } else if let Some(word) = source.first() {
        out.extend(word.chars().take(2).flat_map(char::to_uppercase));
    }
    if out.is_empty() { "♪".to_owned() } else { out }
}

/// Text lines for a cover at a minimum side length in pixels.
pub(crate) fn cover_lines(fallback: &CoverFallback, min_side: u32) -> CoverLines {
    if fallback.recap {
        let (main, small) = split_recap_title(&fallback.title);
        if min_side <= 64 {
            let big = year_only(&fallback.title).unwrap_or_else(|| {
                let short = shorten_english_months(&main);
                short
                    .split(['-', ' '])
                    .next()
                    .filter(|part| !part.is_empty())
                    .unwrap_or(short.as_str())
                    .to_owned()
            });
            return CoverLines { big, small: None };
        }
        CoverLines {
            big: shorten_english_months(&main),
            small: Some(small.unwrap_or_else(|| "Recap".to_owned())),
        }
    } else {
        CoverLines { big: initials(&fallback.title), small: None }
    }
}

fn hsl(hue: f32, saturation: f32, lightness: f32) -> Color32 {
    let hue = hue.rem_euclid(360.0);
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let h = hue / 60.0;
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as i32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = lightness - chroma / 2.0;
    let channel = |value: f32| ((value + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(channel(r), channel(g), channel(b))
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |x: u8, y: u8| (x as f32 * (1.0 - t) + y as f32 * t).round() as u8;
    Color32::from_rgb(channel(a.r(), b.r()), channel(a.g(), b.g()), channel(a.b(), b.b()))
}

fn blend_pixel(image: &mut ColorImage, x: i32, y: i32, color: Color32, alpha: f32) {
    let [width, height] = image.resolution();
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return;
    }
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    let pixel = &mut image.pixels_mut()[y as usize * width + x as usize];
    let mix_channel = |dst: u8, src: u8| {
        (dst as f32 * (1.0 - alpha) + src as f32 * alpha).round().clamp(0.0, 255.0) as u8
    };
    *pixel = Color32::from_rgba_unmultiplied(
        mix_channel(pixel.r(), color.r()),
        mix_channel(pixel.g(), color.g()),
        mix_channel(pixel.b(), color.b()),
        255,
    );
}

fn measure_text(font: &FontArc, text: &str, size: f32, tracking: f32) -> (f32, f32, f32) {
    let scaled = font.as_scaled(PxScale::from(size));
    let mut width = 0.0f32;
    let mut count = 0usize;
    for ch in text.chars() {
        width += scaled.h_advance(scaled.glyph_id(ch));
        count += 1;
    }
    if count > 1 {
        width += tracking * (count - 1) as f32;
    }
    (width, scaled.ascent(), scaled.descent())
}

fn fit_size(
    font: &FontArc,
    text: &str,
    max_width: f32,
    start: f32,
    min: f32,
    tracking: f32,
) -> f32 {
    let (width, _, _) = measure_text(font, text, start, tracking);
    if width <= max_width || width <= 0.0 {
        return start;
    }
    (start * max_width / width).max(min)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_centered(
    image: &mut ColorImage,
    font: &FontArc,
    text: &str,
    center_x: f32,
    center_y: f32,
    max_width: f32,
    start_size: f32,
    min_size: f32,
    tracking: f32,
    color: Color32,
    alpha: f32,
) {
    if text.trim().is_empty() {
        return;
    }
    let size = fit_size(font, text, max_width, start_size, min_size, tracking).round().max(1.0);
    let scale = PxScale::from(size);
    let scaled = font.as_scaled(scale);
    let (width, ascent, descent) = measure_text(font, text, size, tracking);
    let center_x = center_x.round();
    let baseline = (center_y + (ascent + descent) * 0.5).round();
    let mut x = (center_x - width * 0.5).round();
    for ch in text.chars() {
        let id: GlyphId = scaled.glyph_id(ch);
        let glyph = id.with_scale_and_position(scale, point(x, baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let left = bounds.min.x.floor() as i32;
            let top = bounds.min.y.floor() as i32;
            outlined.draw(|gx, gy, coverage| {
                blend_pixel(image, left + gx as i32, top + gy as i32, color, alpha * coverage);
            });
        }
        x += scaled.h_advance(id) + tracking;
    }
}

fn paint_background(image: &mut ColorImage, fallback: &CoverFallback) {
    let [width, height] = image.resolution();
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let seed = fallback.seed;
    // Red and dark red for recaps; other covers are dark red or neutral grey.
    let hue = (352.0 + (seed % 16) as f32) % 360.0;
    let shade = ((seed >> 9) % 8) as f32 / 100.0;
    let (base, accent) = if fallback.recap {
        (hsl(hue, 0.78, 0.10 + shade), hsl(hue, 0.78, 0.33 + shade))
    } else if seed % 2 == 0 {
        (hsl(hue, 0.55, 0.11 + shade), hsl(hue, 0.55, 0.25 + shade))
    } else {
        (hsl(0.0, 0.0, 0.10 + shade), hsl(0.0, 0.0, 0.24 + shade))
    };
    let cx = w * (0.68 + ((seed >> 17) % 18) as f32 / 100.0);
    let cy = h * (0.20 + ((seed >> 23) % 22) as f32 / 100.0);
    let radius = w.min(h) * (0.42 + ((seed >> 31) % 14) as f32 / 100.0);
    let cx2 = w * (0.16 + ((seed >> 37) % 20) as f32 / 100.0);
    let cy2 = h * (0.82 - ((seed >> 43) % 18) as f32 / 100.0);
    let radius2 = w.min(h) * (0.28 + ((seed >> 47) % 12) as f32 / 100.0);
    for y in 0..height {
        for x in 0..width {
            let fx = x as f32;
            let fy = y as f32;
            let t = (fx / w * 0.62 + fy / h * 0.38).clamp(0.0, 1.0);
            let mut color = mix(base, accent, t * t * (3.0 - 2.0 * t));
            let d1 = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            if d1 < radius {
                let edge = ((radius - d1) / (w.min(h) * 0.035)).clamp(0.0, 1.0);
                color = mix(color, Color32::from_rgb(255, 255, 255), 0.085 * edge);
            }
            let ring = (d1 - radius * 0.72).abs();
            if ring < w.min(h) * 0.012 {
                color = mix(color, Color32::from_rgb(255, 255, 255), 0.10);
            }
            let d2 = ((fx - cx2).powi(2) + (fy - cy2).powi(2)).sqrt();
            if d2 < radius2 {
                let edge = ((radius2 - d2) / (w.min(h) * 0.04)).clamp(0.0, 1.0);
                color = mix(color, Color32::from_rgb(255, 255, 255), 0.07 * edge);
            }
            image.pixels_mut()[y * width + x] = color;
        }
    }
}

/// Whether the big line can stay on one line by shrinking instead of wrapping.
fn fits_one_line_by_shrinking(font: &FontArc, text: &str, max_width: f32, big_size: f32) -> bool {
    let (one_line, _, _) = measure_text(font, text, big_size, 0.0);
    if one_line <= max_width {
        return true;
    }
    let fit = fit_size(font, text, max_width, big_size, 1.0, 0.0);
    fit >= (big_size * 0.52).max(10.0)
}

/// Rasterizes one fallback cover into an RGBA image of `width` x `height`.
pub(crate) fn draw_cover(fallback: &CoverFallback, width: u32, height: u32) -> ColorImage {
    let width = width.max(1);
    let height = height.max(1);
    let mut image = ColorImage::filled([width as usize, height as usize], Color32::BLACK);
    paint_background(&mut image, fallback);
    let font = bold_font();
    let min_side = width.min(height);
    let lines = cover_lines(fallback, min_side);
    let center_x = width as f32 * 0.5;
    let max_width = width as f32 * 0.84;
    let white = Color32::from_rgb(255, 250, 250);

    if fallback.recap {
        if let Some(small) = &lines.small {
            let small_size = (min_side as f32 * 0.115).clamp(10.0, 20.0);
            let big_size = (min_side as f32 * 0.34).clamp(18.0, 62.0);
            let gap = big_size * 0.28;
            let text_height = small_size + gap + big_size * 0.95;
            let top = (height as f32 - text_height) * 0.5;
            draw_text_centered(
                &mut image,
                font,
                small,
                center_x,
                top + small_size * 0.55,
                max_width,
                small_size,
                8.0,
                0.06 * small_size,
                white,
                0.78,
            );
            let big_center = top + small_size + gap + big_size * 0.48;
            // Two lines when a long season does not fit large on one line.
            let (one_line, _, _) = measure_text(font, &lines.big, big_size, 0.0);
            if one_line > max_width
                && !fits_one_line_by_shrinking(font, &lines.big, max_width, big_size)
                && let Some((first, second)) = split_two_lines(&lines.big)
            {
                let line_size = big_size * 0.86;
                let line_gap = line_size * 0.92;
                draw_text_centered(
                    &mut image,
                    font,
                    &first,
                    center_x,
                    big_center - line_gap * 0.5,
                    max_width,
                    line_size,
                    12.0,
                    0.0,
                    white,
                    0.96,
                );
                draw_text_centered(
                    &mut image,
                    font,
                    &second,
                    center_x,
                    big_center + line_gap * 0.5,
                    max_width,
                    line_size,
                    12.0,
                    0.0,
                    white,
                    0.96,
                );
            } else {
                draw_text_centered(
                    &mut image, font, &lines.big, center_x, big_center, max_width, big_size, 12.0,
                    0.0, white, 0.96,
                );
            }
        } else {
            let big_size = (min_side as f32 * 0.52).clamp(12.0, 62.0);
            draw_text_centered(
                &mut image,
                font,
                &lines.big,
                center_x,
                height as f32 * 0.5,
                max_width,
                big_size,
                10.0,
                0.0,
                white,
                0.96,
            );
        }
    } else {
        let size = (min_side as f32 * 0.42).clamp(14.0, 64.0);
        draw_text_centered(
            &mut image,
            font,
            &lines.big,
            center_x,
            height as f32 * 0.5,
            max_width,
            size,
            10.0,
            0.02 * size,
            white,
            0.94,
        );
    }
    image
}

fn split_two_lines(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if let Some(index) = trimmed.rfind(' ') {
        let (a, b) = trimmed.split_at(index);
        if !a.trim().is_empty() && !b.trim().is_empty() {
            return Some((a.trim().to_owned(), b.trim().to_owned()));
        }
    }
    if let Some(index) = trimmed.find('-') {
        let (a, b) = trimmed.split_at(index + 1);
        if !a.trim().is_empty() && !b.trim().is_empty() {
            return Some((a.trim().to_owned(), b.trim().to_owned()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recap_titles_split_into_year_or_season_and_recap_word() {
        let lines = cover_lines(&CoverFallback::new("PLrecap2026", "2026 Recap"), 128);
        assert_eq!(lines.big, "2026");
        assert_eq!(lines.small.as_deref(), Some("Recap"));

        let lines = cover_lines(&CoverFallback::new("PLrecapJun", "June-August Recap '26"), 128);
        assert_eq!(lines.big, "Jun-Aug '26");
        assert_eq!(lines.small.as_deref(), Some("Recap"));

        let lines = cover_lines(&CoverFallback::new("PLrecapSep", "September-November Recap"), 128);
        assert_eq!(lines.big, "Sep-Nov");
        assert_eq!(lines.small.as_deref(), Some("Recap"));

        // Text is kept in the language given; the recap word comes from the title.
        let lines = cover_lines(&CoverFallback::new("PLrecapDe", "Rückblick 2026"), 128);
        assert_eq!(lines.big, "2026");
        assert_eq!(lines.small.as_deref(), Some("Rückblick"));
    }

    #[test]
    fn small_covers_show_the_year_only_and_other_playlists_show_initials() {
        let lines = cover_lines(&CoverFallback::new("PLrecap2026", "2026 Recap"), 48);
        assert_eq!(lines.big, "2026");
        assert_eq!(lines.small, None);

        let lines = cover_lines(&CoverFallback::new("PLrecapJun", "June-August Recap '26"), 48);
        assert_eq!(lines.big, "2026");
        assert_eq!(lines.small, None);

        let lines = cover_lines(&CoverFallback::new("PLrecapSep", "September-November Recap"), 48);
        assert_eq!(lines.big, "Sep");
        assert_eq!(lines.small, None);

        let lines = cover_lines(&CoverFallback::new("PLmix", "Mellow Pop Classics"), 128);
        assert_eq!(lines.big, "MP");
        assert_eq!(lines.small, None);
        assert_eq!(initials("Chill"), "CH");
    }

    #[test]
    fn recap_gradients_vary_stably_with_the_id() {
        let a = CoverFallback::new("PLrecap_a", "2026 Recap");
        let b = CoverFallback::new("PLrecap_b", "2026 Recap");
        assert_ne!(a.seed, b.seed);
        let image_a = draw_cover(&a, 96, 96);
        let image_a2 = draw_cover(&a, 96, 96);
        let image_b = draw_cover(&b, 96, 96);
        assert_eq!(image_a.pixels(), image_a2.pixels(), "same id draws the same cover");
        assert_ne!(image_a.pixels(), image_b.pixels(), "different recaps vary");
        // A red background rather than the old grey disc.
        let pixel = image_a.pixels()[48 * 96 + 48];
        assert!(
            pixel.r() > pixel.b().saturating_add(30) && pixel.r() > pixel.g().saturating_add(30),
            "expected red, got {pixel:?}"
        );
    }

    #[test]
    fn sep_nov_stays_on_one_line_when_it_can_shrink() {
        let font = bold_font();
        // Shelf-card size from the 1280x800 shot.
        assert!(fits_one_line_by_shrinking(font, "Sep-Nov", 112.0, 47.6));
        // The longer season still wraps as before.
        assert!(!fits_one_line_by_shrinking(font, "Jun-Aug '26", 112.0, 47.6));
        // Playlist-header size.
        assert!(fits_one_line_by_shrinking(font, "Sep-Nov", 128.0, 51.7));
    }

    #[test]
    fn drawing_works_at_48_and_header_sizes() {
        for size in [48u32, 152, 256] {
            let image = draw_cover(&CoverFallback::new("PLrecap2026", "2026 Recap"), size, size);
            assert_eq!(image.resolution(), [size as usize, size as usize]);
            assert!(image.pixels().iter().any(|pixel| pixel.r() > 200 && pixel.g() > 180));
        }
    }
}
