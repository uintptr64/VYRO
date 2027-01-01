//! Theme tokens for light and dark modes with a configurable accent.
//!
//! Owned by the contract layer: settings and pages both read these tokens; neither
//! hard-codes colours. `apply_egui` installs the tokens into an `egui::Context`
//! (`Visuals` + spacing) so custom widgets pick them up automatically. A future
//! hot-reloaded theme file maps onto [`ThemeTokens`] rather than CSS injection.

/// An sRGB colour with alpha, independent of the rendering backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (`255` is opaque).
    pub a: u8,
}

impl Color {
    /// Opaque RGB.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// RGBA.
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// From a `0xRRGGBB` literal.
    pub const fn from_hex(hex: u32) -> Self {
        Self {
            r: ((hex >> 16) & 0xff) as u8,
            g: ((hex >> 8) & 0xff) as u8,
            b: (hex & 0xff) as u8,
            a: 255,
        }
    }

    /// Same colour with a different alpha.
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Converts to an egui colour.
    pub fn to_color32(self) -> egui::Color32 {
        egui::Color32::from_rgba_unmultiplied(self.r, self.g, self.b, self.a)
    }
}

impl From<Color> for egui::Color32 {
    fn from(value: Color) -> Self {
        value.to_color32()
    }
}

/// The one accent: YouTube red.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AccentColor {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl AccentColor {
    /// The accent.
    pub const RED: Self = Self { r: 0xFF, g: 0x00, b: 0x00 };

    /// Converts to an opaque [`Color`].
    pub const fn color(self) -> Color {
        Color::rgb(self.r, self.g, self.b)
    }

    /// Converts to an opaque egui colour.
    pub fn to_color32(self) -> egui::Color32 {
        self.color().to_color32()
    }
}

/// Corner radius of rows, menu entries and small controls.
pub const RADIUS_CONTROL: u8 = 8;
/// Corner radius of cards, panels, dialogs, menus and toasts.
pub const RADIUS_PANEL: u8 = 12;

/// The complete set of colours the UI is allowed to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeTokens {
    /// Accent preset.
    pub accent: AccentColor,
    /// App / content background.
    pub background: Color,
    /// Raised surfaces (sidebar, player bar, cards, panels).
    pub surface: Color,
    /// Secondary surface (inputs, chips, hovered rows).
    pub surface_alt: Color,
    /// Highest surface (hovered controls on `surface_alt`, pressed rows).
    pub surface_raised: Color,
    /// Primary text on background/surface.
    pub text: Color,
    /// Secondary text.
    pub text_muted: Color,
    /// Text and icons of disabled controls.
    pub text_disabled: Color,
    /// Dividers and outlines.
    pub border: Color,
    /// Outlines of hovered controls and pill buttons.
    pub border_strong: Color,
    /// Fill of the queue's "now playing" card.
    pub card: Color,
    /// The white of surface outlines; see `paint::outline_ring`.
    pub outline: Color,
    /// Error / destructive.
    pub danger: Color,
    /// Success.
    pub success: Color,
    /// Warning.
    pub warning: Color,
    /// Neutral information.
    pub info: Color,
    /// Selection / highlight background.
    pub selection: Color,
    /// Page light; off (alpha 0).
    pub glow: Color,
    /// First stop of the accent pair (progress fill, indicators). Equal to
    /// `accent_end` in the built-in theme.
    pub accent_start: Color,
    /// Second stop of the accent pair.
    pub accent_end: Color,
    /// First stop of the fill of primary buttons, active chips and play discs.
    pub fill_start: Color,
    /// Second stop of that fill.
    pub fill_end: Color,
    /// Text and icons on that fill.
    pub on_fill: Color,
    /// The white Premium word in the bar and account menu.
    pub premium_ink: Color,
    /// The player bar.
    pub bar: Color,
    /// Whether Windows High Contrast is active: text, borders and focus are raised to
    /// pure black/white, borders and text are raised to the maximum.
    pub high_contrast: bool,
}

impl ThemeTokens {
    /// The app's one theme: pure black, neutral greys, white, and YouTube red
    /// as the accent. No gradients and no page light. Chill and Focus share it.
    pub fn dark() -> Self {
        let black = Color::from_hex(0x00_00_00);
        let white = Color::from_hex(0xFF_FF_FF);
        let accent = AccentColor::RED;
        Self {
            accent,
            background: black,
            surface: black,
            surface_alt: Color::from_hex(0x0E_0E_0E),
            surface_raised: Color::from_hex(0x1C_1C_1C),
            text: white,
            text_muted: Color::from_hex(0xAD_AD_AD),
            text_disabled: Color::from_hex(0x6E_6E_6E),
            border: white.with_alpha(14),
            border_strong: white.with_alpha(66),
            card: black,
            outline: white,
            danger: Color::from_hex(0xFF_8A_80),
            success: Color::from_hex(0x45_D9_95),
            warning: Color::from_hex(0xF7_B8_4B),
            info: Color::from_hex(0x8A_B4_FF),
            selection: white.with_alpha(30),
            glow: black.with_alpha(0),
            accent_start: accent.color(),
            accent_end: accent.color(),
            fill_start: white,
            fill_end: white,
            on_fill: black,
            premium_ink: white,
            bar: black,
            high_contrast: false,
        }
    }

    /// Raises text, borders and focus contrast to the maximum for High Contrast mode.
    ///
    /// Turning High Contrast back off restores the normal palette.
    pub fn with_high_contrast(mut self, enabled: bool) -> Self {
        let was_high = self.high_contrast;
        self.high_contrast = enabled;
        if enabled {
            let (strong, paper) = (Color::rgb(0xFF, 0xFF, 0xFF), Color::rgb(0, 0, 0));
            self.text = strong;
            self.text_muted = strong;
            self.border = strong;
            self.border_strong = strong;
            self.background = paper;
            self.surface = paper;
            self.bar = paper;
            self.glow = self.glow.with_alpha(0);
            self.card = paper;
            self.accent_start = self.accent_end;
            self.fill_start = self.fill_end;
        } else if was_high {
            self = ThemeTokens::dark();
        }
        self
    }

    /// The accent as an opaque [`Color`].
    pub fn accent_color(&self) -> Color {
        self.accent.color()
    }

    /// Text/icon colour to draw on top of the primary fill.
    pub fn on_accent(&self) -> Color {
        self.on_fill
    }

    /// Installs the tokens as the active egui visuals and base spacing.
    pub fn apply_egui(&self, ctx: &egui::Context) {
        ctx.set_theme(egui::Theme::Dark);
        let mut visuals = egui::Visuals::dark();
        let stroke = |color: Color| egui::Stroke::new(1.0, color.to_color32());
        let radius = egui::CornerRadius::same(RADIUS_CONTROL);
        visuals.dark_mode = true;
        visuals.panel_fill = self.background.to_color32();
        visuals.window_fill = self.surface.to_color32();
        visuals.faint_bg_color = self.surface_alt.to_color32();
        visuals.extreme_bg_color = self.surface_alt.to_color32();
        visuals.override_text_color = Some(self.text.to_color32());
        visuals.hyperlink_color = self.accent.to_color32();
        visuals.warn_fg_color = self.warning.to_color32();
        visuals.error_fg_color = self.danger.to_color32();
        visuals.window_stroke = crate::widgets::paint::edge(self);
        visuals.window_fill = self.surface_alt.to_color32();
        let rim = crate::widgets::paint::soft_shadow(self.surface_alt.to_color32());
        visuals.window_shadow = egui::Shadow { blur: 10, ..rim };
        visuals.popup_shadow = egui::Shadow { blur: 8, ..rim };
        visuals.window_corner_radius = egui::CornerRadius::same(RADIUS_PANEL);
        visuals.menu_corner_radius = egui::CornerRadius::same(RADIUS_PANEL);
        visuals.widgets.noninteractive.bg_fill = self.surface.to_color32();
        visuals.widgets.noninteractive.weak_bg_fill = self.surface.to_color32();
        visuals.widgets.noninteractive.bg_stroke = stroke(self.border);
        visuals.widgets.noninteractive.fg_stroke = stroke(self.text);
        visuals.widgets.inactive.bg_fill = self.surface_alt.to_color32();
        visuals.widgets.inactive.weak_bg_fill = self.surface_alt.to_color32();
        visuals.widgets.inactive.bg_stroke = crate::widgets::paint::edge(self);
        visuals.widgets.inactive.fg_stroke = stroke(self.text);
        visuals.widgets.hovered.bg_fill = self.surface_raised.to_color32();
        visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_gray(0x16);
        // egui draws keyboard focus with this style too: keep a dim line, and
        // a clear one in High Contrast.
        visuals.widgets.hovered.bg_stroke =
            stroke(if self.high_contrast { self.text } else { self.border });
        visuals.widgets.hovered.fg_stroke = stroke(self.text);
        visuals.widgets.active.bg_fill = self.selection.to_color32();
        visuals.widgets.active.weak_bg_fill = self.selection.to_color32();
        visuals.widgets.active.bg_stroke = stroke(self.accent.color());
        visuals.widgets.active.fg_stroke = stroke(self.text);
        visuals.widgets.open.bg_fill = self.surface_alt.to_color32();
        visuals.widgets.open.weak_bg_fill = self.surface_alt.to_color32();
        visuals.widgets.open.bg_stroke = crate::widgets::paint::edge(self);
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = radius;
        }
        visuals.selection.bg_fill = self.selection.to_color32();
        visuals.selection.stroke = stroke(self.text);
        ctx.set_visuals(visuals);
        // Hover and toggle transitions are short and only repaint while they run.
        let animation_time =
            if ytm_os::prefers_reduced_motion() { 0.0 } else { crate::widgets::motion::HOVER };
        ctx.all_styles_mut(|style| {
            style.animation_time = animation_time;
            style.spacing.item_spacing = egui::vec2(8.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 6.0);
            // Thin and dim, only while scrolling or with the pointer there,
            // and in a lane of its own beside the rows.
            let mut scroll = egui::style::ScrollStyle::floating();
            scroll.bar_width = 6.0;
            scroll.floating_width = 3.0;
            scroll.floating_allocated_width = 9.0;
            scroll.dormant_handle_opacity = 0.0;
            scroll.active_handle_opacity = 0.3;
            scroll.interact_handle_opacity = 0.6;
            scroll.dormant_background_opacity = 0.0;
            scroll.active_background_opacity = 0.0;
            scroll.interact_background_opacity = 0.0;
            style.spacing.scroll = scroll;
            // `set_visuals` above brought egui's text defaults back.
            crate::widgets::fonts::apply_text_options(&mut style.visuals.text_options);
        });
    }
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::dark()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::style::{contrast_ratio, over};

    #[test]
    fn colours_convert_to_egui() {
        let color = Color::from_hex(0x11_22_33);
        assert_eq!(color, Color::rgb(0x11, 0x22, 0x33));
        assert_eq!(color.with_alpha(7).a, 7);
        let converted: egui::Color32 = color.into();
        assert_eq!(converted, egui::Color32::from_rgb(0x11, 0x22, 0x33));
    }

    #[test]
    fn a_theme_change_keeps_the_text_options() {
        let ctx = egui::Context::default();
        crate::widgets::fonts::configure_text_options(&ctx);
        ThemeTokens::dark().apply_egui(&ctx);
        assert!(ctx.global_style().visuals.text_options.subpixel_binning);
    }

    #[test]
    fn apply_egui_is_dark_even_when_the_system_is_light() {
        let ctx = egui::Context::default();
        ctx.set_theme(egui::Theme::Light);
        ThemeTokens::dark().apply_egui(&ctx);
        let style = ctx.style_of(ctx.theme());
        assert_eq!(style.visuals.panel_fill, ThemeTokens::dark().background.to_color32());
        assert!(style.visuals.dark_mode);
    }

    #[test]
    fn high_contrast_raises_text_and_keeps_flat_fills() {
        let normal = ThemeTokens::dark();
        assert!(!normal.high_contrast);
        let high = normal.clone().with_high_contrast(true);
        assert_eq!(high.accent_start, high.accent_end);
        assert_eq!(high.fill_start, high.fill_end);
        for bg in [high.background, high.surface, high.surface_alt] {
            let bg = bg.to_color32();
            for fg in [high.text, high.text_muted, high.border] {
                let ratio = contrast_ratio(fg.to_color32(), bg);
                assert!(ratio >= 7.0, "{fg:?} on {bg:?} is {ratio}");
            }
        }
        assert_eq!(high.with_high_contrast(false), normal);
    }

    #[test]
    fn palette_meets_contrast_minimums() {
        let t = ThemeTokens::dark();
        let ratio = contrast_ratio(t.premium_ink.to_color32(), t.bar.to_color32());
        assert!(ratio >= 4.5, "Premium word on the bar: {ratio}");
        for end in [t.fill_start, t.fill_end] {
            let ratio = contrast_ratio(t.on_accent().to_color32(), end.to_color32());
            assert!(ratio >= 4.5, "button ink on {end:?}: {ratio}");
        }
        // The player bar: text along all of it, and the filled rails still stand out.
        for bg in [t.bar] {
            let bg = bg.to_color32();
            for fg in [t.text, t.text_muted] {
                let ratio = contrast_ratio(fg.to_color32(), bg);
                assert!(ratio >= 4.5, "{fg:?} on the bar {bg:?}: {ratio}");
            }
            for fill in [t.accent_start, t.accent_end] {
                let ratio = contrast_ratio(fill.to_color32(), bg);
                assert!(ratio >= 3.0, "{fill:?} on the bar {bg:?}: {ratio}");
            }
        }
        for bg in [t.background, t.surface, t.surface_alt] {
            let bg = bg.to_color32();
            for fg in [t.text, t.text_muted, t.danger, t.success, t.warning, t.info] {
                let ratio = contrast_ratio(fg.to_color32(), bg);
                assert!(ratio >= 4.5, "{fg:?} on {bg:?}: {ratio}");
            }
            // Selected rows keep body text readable.
            let selected = over(t.selection.to_color32(), bg);
            assert!(contrast_ratio(t.text.to_color32(), selected) >= 4.5);
            let ratio = contrast_ratio(t.accent.to_color32(), bg);
            assert!(ratio >= 3.0, "red on {bg:?}: {ratio}");
        }
    }

    #[test]
    fn the_page_is_black_the_accent_red_and_the_play_fill_white() {
        let t = ThemeTokens::dark();
        assert_eq!(t.background, Color::rgb(0, 0, 0));
        assert_eq!(t.accent_start, Color::from_hex(0xFF_00_00));
        assert_eq!(t.accent_end, t.accent_start);
        assert_eq!(t.fill_start, Color::rgb(255, 255, 255));
        // Surfaces and text are neutral.
        for c in [t.surface, t.surface_alt, t.surface_raised, t.text, t.text_muted, t.outline] {
            assert!(c.r == c.g && c.g == c.b, "{c:?}");
        }
        // Red words are lightened wherever pure red would be too dim.
        for bg in [t.background, t.surface_alt, t.surface_raised] {
            let bg = bg.to_color32();
            let red = crate::widgets::style::accent_text(&t, bg);
            assert!(contrast_ratio(red, bg) >= 4.5, "red words on {bg:?}");
        }
    }
}
