//! Contrast-safe colour helpers and shared visual tokens for widgets.
//!
//! The contract theme tokens are used as-is for fills and outlines; text drawn by
//! these widgets goes through [`accessible_fg`] so every foreground reaches at
//! least 4.5:1 against the surface it is painted on in both light and dark mode.

use egui::{Color32, CornerRadius, Frame, Margin, Stroke, StrokeKind};

use crate::theme::ThemeTokens;

/// Blends opaque `fg` over opaque `bg` using sRGB channels (UI-level colour maths).
pub fn blend(fg: Color32, bg: Color32, alpha: f32) -> Color32 {
    let alpha = alpha.clamp(0.0, 1.0);
    let f = fg.to_srgba_unmultiplied();
    let b = bg.to_srgba_unmultiplied();
    let mix = |x: u8, y: u8| -> u8 {
        (f32::from(x) * alpha + f32::from(y) * (1.0 - alpha)).round().clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(mix(f[0], b[0]), mix(f[1], b[1]), mix(f[2], b[2]))
}

/// Composites a possibly translucent `color` over an opaque `bg`.
pub fn over(color: Color32, bg: Color32) -> Color32 {
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    blend(Color32::from_rgb(r, g, b), bg, f32::from(a) / 255.0)
}

/// WCAG relative luminance of an opaque colour.
pub fn relative_luminance(color: Color32) -> f32 {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    let channel = |value: u8| -> f32 {
        let c = f32::from(value) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// WCAG contrast ratio between two opaque colours (`1.0..=21.0`).
pub fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Adjusts `fg` toward black or white until it reaches `min_ratio` on `bg`.
///
/// When a token already passes, it is returned unchanged so the palette stays
/// faithful; only failing combinations are darkened/lightened.
pub fn ensure_contrast(fg: Color32, bg: Color32, min_ratio: f32) -> Color32 {
    let fg = over(fg, bg);
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let dark = Color32::from_rgb(8, 10, 14);
    let target = if contrast_ratio(dark, bg) >= contrast_ratio(Color32::WHITE, bg) {
        dark
    } else {
        Color32::WHITE
    };
    let f = fg.to_srgba_unmultiplied();
    let t = target.to_srgba_unmultiplied();
    let mut low = 0.0f32;
    let mut high = 1.0f32;
    let mut best = target;
    for _ in 0..16 {
        let mid = (low + high) * 0.5;
        let mix = |a: u8, b: u8| -> u8 {
            (f32::from(a) * (1.0 - mid) + f32::from(b) * mid).round() as u8
        };
        let candidate = Color32::from_rgb(mix(f[0], t[0]), mix(f[1], t[1]), mix(f[2], t[2]));
        if contrast_ratio(candidate, bg) >= min_ratio {
            best = candidate;
            high = mid;
        } else {
            low = mid;
        }
    }
    best
}

/// Foreground text/icon colour guaranteed at least 4.5:1 on `bg`.
pub fn accessible_fg(fg: Color32, bg: Color32) -> Color32 {
    ensure_contrast(fg, bg, 4.5)
}

/// Fill for accent primary buttons (red Play buttons): slightly darkened from
/// the token accent when needed so white ink reaches 4.9:1, matching the
/// original white-on-red Play buttons while keeping AA contrast.
pub fn accent_fill(tokens: &ThemeTokens) -> Color32 {
    let accent = tokens.accent.to_color32();
    let white = Color32::WHITE;
    if contrast_ratio(white, accent) >= 4.9 {
        return accent;
    }
    let mut t = 0.0f32;
    while t <= 1.0 {
        let mixed = blend(Color32::BLACK, accent, t);
        if contrast_ratio(white, mixed) >= 4.9 {
            return mixed;
        }
        t += 0.02;
    }
    Color32::BLACK
}

/// Readable foreground for text on an accent/semantic filled surface.
pub fn on_fill(fill: Color32, tokens: &ThemeTokens) -> Color32 {
    let _ = tokens;
    let dark = Color32::from_rgb(8, 10, 14);
    let light = Color32::WHITE;
    if contrast_ratio(dark, fill) >= contrast_ratio(light, fill) {
        ensure_contrast(dark, fill, 4.5)
    } else {
        ensure_contrast(light, fill, 4.5)
    }
}

/// The accent colour as readable text on `bg` (>= 4.5:1).
pub fn accent_text(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    let red = tokens.accent.to_color32();
    let light = blend(Color32::WHITE, red, 0.24);
    accessible_fg(light, bg)
}

/// Muted text colour adjusted for `bg` (>= 4.5:1).
pub fn muted_text(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    accessible_fg(tokens.text_muted.to_color32(), bg)
}

/// Primary text colour adjusted for `bg` (>= 4.5:1).
pub fn text_color(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    accessible_fg(tokens.text.to_color32(), bg)
}

/// Danger text colour adjusted for `bg` (>= 4.5:1).
pub fn danger_text(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    accessible_fg(tokens.danger.to_color32(), bg)
}

/// Success text colour adjusted for `bg` (>= 4.5:1).
pub fn success_text(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    accessible_fg(tokens.success.to_color32(), bg)
}

/// Warning text colour adjusted for `bg` (>= 4.5:1).
pub fn warning_text(tokens: &ThemeTokens, bg: Color32) -> Color32 {
    accessible_fg(tokens.warning.to_color32(), bg)
}

/// The selected-row/surface fill composited onto an opaque base.
pub fn selection_fill(tokens: &ThemeTokens, base: Color32) -> Color32 {
    over(tokens.selection.to_color32(), base)
}

/// Standard 2 px focus stroke for keyboard focus visibility (3 px in High Contrast).
pub fn focus_stroke(tokens: &ThemeTokens) -> Stroke {
    if tokens.high_contrast {
        Stroke::new(3.0, tokens.text.to_color32())
    } else {
        Stroke::new(2.0, accent_text(tokens, tokens.background.to_color32()))
    }
}

/// Standard focus ring for keyboard focus visibility.
pub fn paint_focus_ring(painter: &egui::Painter, rect: egui::Rect, tokens: &ThemeTokens) {
    paint_focus_ring_radius(painter, rect, crate::theme::RADIUS_CONTROL, tokens);
}

/// [`paint_focus_ring`] for controls with their own corner radius (pills, circles).
pub fn paint_focus_ring_radius(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: u8,
    tokens: &ThemeTokens,
) {
    painter.rect_stroke(
        rect.expand(1.5),
        CornerRadius::same(radius.saturating_add(1)),
        focus_stroke(tokens),
        StrokeKind::Outside,
    );
}

/// A raised card frame using theme tokens.
pub fn card_frame(tokens: &ThemeTokens) -> Frame {
    Frame::new()
        .fill(tokens.surface_alt.to_color32())
        .shadow(crate::widgets::paint::soft_shadow(tokens.surface_alt.to_color32()))
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(CornerRadius::same(crate::theme::RADIUS_PANEL))
        .inner_margin(Margin::same(10))
}

/// A flat panel frame with uniform padding.
pub fn panel_frame(tokens: &ThemeTokens, margin: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_alt.to_color32())
        .shadow(crate::widgets::paint::soft_shadow(tokens.surface_alt.to_color32()))
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(CornerRadius::same(crate::theme::RADIUS_PANEL))
        .inner_margin(Margin::same(margin))
}

/// A compact chip/badge frame.
pub fn chip_frame(tokens: &ThemeTokens) -> Frame {
    Frame::new()
        .fill(tokens.surface_alt.to_color32())
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_contrast_focus_stroke_is_thicker_and_high_contrast() {
        let tokens = ThemeTokens::dark().with_high_contrast(true);
        let stroke = focus_stroke(&tokens);
        assert_eq!(stroke.width, 3.0);
        assert!(
            contrast_ratio(stroke.color, tokens.background.to_color32()) >= 7.0,
            "focus contrast too low"
        );
        let normal = ThemeTokens::dark();
        assert_eq!(focus_stroke(&normal).width, 2.0);
    }

    #[test]
    fn theme_text_pairs_meet_aa() {
        let tokens = ThemeTokens::dark();
        let backgrounds = [
            tokens.background.to_color32(),
            tokens.surface.to_color32(),
            tokens.surface_alt.to_color32(),
            selection_fill(&tokens, tokens.surface.to_color32()),
            selection_fill(&tokens, tokens.background.to_color32()),
        ];
        for bg in backgrounds {
            for fg in [
                text_color(&tokens, bg),
                muted_text(&tokens, bg),
                danger_text(&tokens, bg),
                success_text(&tokens, bg),
                warning_text(&tokens, bg),
                accent_text(&tokens, bg),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(ratio >= 4.5, "contrast {ratio:.2} for {fg:?} on {bg:?}");
            }
        }
        let accent_fill = tokens.accent.to_color32();
        assert!(contrast_ratio(on_fill(accent_fill, &tokens), accent_fill) >= 4.5);
    }

    #[test]
    fn contrast_helpers_are_math_correct() {
        assert!((contrast_ratio(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 0.01);
        assert!((contrast_ratio(Color32::WHITE, Color32::WHITE) - 1.0).abs() < 0.001);
        let blended = blend(Color32::WHITE, Color32::BLACK, 0.5);
        assert!(blended.r() >= 127 && blended.r() <= 128);
        let adjusted = ensure_contrast(Color32::from_gray(128), Color32::from_gray(130), 4.5);
        assert!(contrast_ratio(adjusted, Color32::from_gray(130)) >= 4.5);
    }

    #[test]
    fn accent_primary_fill_keeps_white_ink_contrast() {
        let tokens = ThemeTokens::dark();
        let fill = accent_fill(&tokens);
        assert!(contrast_ratio(Color32::WHITE, fill) >= 4.9);
        assert_eq!(on_fill(fill, &tokens), Color32::WHITE, "Play button ink must be white");
        assert!(fill.r() > 150, "primary fill should stay a red, not near-black: {fill:?}");
    }
}
