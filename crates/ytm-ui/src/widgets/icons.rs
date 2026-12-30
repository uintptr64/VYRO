//! Google Material Symbols Rounded icons, rendered from the bundled icon fonts.
//!
//! The fonts are Apache-2.0 subsets of Google's official Material Symbols
//! Rounded variable font (`FILL=0` and `FILL=1`, `wght=400`, `opsz=24`,
//! `GRAD=0`), covering only the glyphs the interface uses. Rendering through
//! epaint's glyph rasteriser keeps icons sharp at every display scale and
//! honours the caller's colour, alpha, hover state and High Contrast palette.

use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Vec2, pos2};

use crate::widgets::fonts::{ensure_icon_fonts, icon_family};

/// Official Material Symbols glyphs used by the interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MaterialSymbol {
    Album,
    PlayArrow,
    Pause,
    SkipNext,
    SkipPrevious,
    Shuffle,
    Repeat,
    RepeatOne,
    Favorite,
    ThumbDown,
    ThumbUp,
    Lyrics,
    QueueMusic,
    DarkMode,
    VolumeUp,
    VolumeDown,
    VolumeOff,
    MoreVert,
    Search,
    Add,
    Delete,
    Close,
    Check,
    ChevronLeft,
    ChevronRight,
    Refresh,
    Warning,
    Home,
    Explore,
    LibraryMusic,
    History,
    Settings,
    Person,
    PlaylistPlay,
    DragIndicator,
    ArrowUpward,
    ArrowDownward,
    Info,
    PushPin,
    KeepOff,
    Equalizer,
    OpenInNew,
    Lock,
    ProgressActivity,
    Remove,
    CropSquare,
    Headphones,
    GridView,
    ViewList,
    Menu,
    Block,
    FilterNone,
    PictureInPictureAlt,
    PipExit,
    ArrowCircleUp,
    Login,
    MusicNote,
    Keyboard,
    Wifi,
}

impl MaterialSymbol {
    /// Every Material Symbols glyph bundled in both font faces.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 59] = [
        Self::Album,
        Self::PlayArrow,
        Self::Pause,
        Self::SkipNext,
        Self::SkipPrevious,
        Self::Shuffle,
        Self::Repeat,
        Self::RepeatOne,
        Self::Favorite,
        Self::ThumbDown,
        Self::ThumbUp,
        Self::Lyrics,
        Self::QueueMusic,
        Self::DarkMode,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::VolumeOff,
        Self::MoreVert,
        Self::Search,
        Self::Add,
        Self::Delete,
        Self::Close,
        Self::Check,
        Self::ChevronLeft,
        Self::ChevronRight,
        Self::Refresh,
        Self::Warning,
        Self::Home,
        Self::Explore,
        Self::LibraryMusic,
        Self::History,
        Self::Settings,
        Self::Person,
        Self::PlaylistPlay,
        Self::DragIndicator,
        Self::ArrowUpward,
        Self::ArrowDownward,
        Self::Info,
        Self::PushPin,
        Self::KeepOff,
        Self::Equalizer,
        Self::OpenInNew,
        Self::Lock,
        Self::ProgressActivity,
        Self::Remove,
        Self::CropSquare,
        Self::Headphones,
        Self::GridView,
        Self::ViewList,
        Self::Menu,
        Self::Block,
        Self::FilterNone,
        Self::PictureInPictureAlt,
        Self::PipExit,
        Self::ArrowCircleUp,
        Self::Login,
        Self::MusicNote,
        Self::Keyboard,
        Self::Wifi,
    ];

    /// Official Material Symbols code point (Private Use Area).
    pub(crate) const fn code_point(self) -> char {
        match self {
            Self::Album => '\u{e019}',
            Self::PlayArrow => '\u{e037}',
            Self::Pause => '\u{e034}',
            Self::SkipNext => '\u{e044}',
            Self::SkipPrevious => '\u{e045}',
            Self::Shuffle => '\u{e043}',
            Self::Repeat => '\u{e040}',
            Self::RepeatOne => '\u{e041}',
            Self::Favorite => '\u{e87e}',
            Self::ThumbDown => '\u{f578}',
            Self::ThumbUp => '\u{f577}',
            Self::Lyrics => '\u{ec0b}',
            Self::QueueMusic => '\u{e03d}',
            Self::DarkMode => '\u{e51c}',
            Self::VolumeUp => '\u{e050}',
            Self::VolumeDown => '\u{e04d}',
            Self::VolumeOff => '\u{e04f}',
            Self::MoreVert => '\u{e5d4}',
            Self::Search => '\u{ef7a}',
            Self::Add => '\u{e145}',
            Self::Delete => '\u{e92e}',
            Self::Close => '\u{e5cd}',
            Self::Check => '\u{e668}',
            Self::ChevronLeft => '\u{e5cb}',
            Self::ChevronRight => '\u{e5cc}',
            Self::Refresh => '\u{e5d5}',
            Self::Warning => '\u{f083}',
            Self::Home => '\u{e9b2}',
            Self::Explore => '\u{e87a}',
            Self::LibraryMusic => '\u{e030}',
            Self::History => '\u{e8b3}',
            Self::Settings => '\u{e8b8}',
            Self::Person => '\u{f0d3}',
            Self::PlaylistPlay => '\u{e05f}',
            Self::DragIndicator => '\u{e945}',
            Self::ArrowUpward => '\u{e5d8}',
            Self::ArrowDownward => '\u{e5db}',
            Self::Info => '\u{e88e}',
            Self::PushPin => '\u{f10d}',
            Self::KeepOff => '\u{e6f9}',
            Self::Equalizer => '\u{e01d}',
            Self::OpenInNew => '\u{e89e}',
            Self::Lock => '\u{e899}',
            Self::ProgressActivity => '\u{e9d0}',
            Self::Remove => '\u{e15b}',
            Self::CropSquare => '\u{e3c6}',
            Self::Headphones => '\u{f01f}',
            Self::GridView => '\u{e9b0}',
            Self::ViewList => '\u{e8ef}',
            Self::Menu => '\u{e5d2}',
            Self::Block => '\u{f08c}',
            Self::FilterNone => '\u{e3e0}',
            Self::PictureInPictureAlt => '\u{e911}',
            Self::PipExit => '\u{f70d}',
            Self::ArrowCircleUp => '\u{f182}',
            Self::Login => '\u{ea77}',
            Self::MusicNote => '\u{e405}',
            Self::Keyboard => '\u{e312}',
            Self::Wifi => '\u{e63e}',
        }
    }

    /// Whether this glyph reads best from the filled face by default.
    pub(crate) const fn filled(self) -> bool {
        matches!(
            self,
            Self::PlayArrow
                | Self::Pause
                | Self::SkipNext
                | Self::SkipPrevious
                | Self::Shuffle
                | Self::Repeat
                | Self::RepeatOne
                | Self::VolumeUp
                | Self::VolumeDown
                | Self::VolumeOff
                | Self::MoreVert
                | Self::DragIndicator
                | Self::Equalizer
                | Self::ProgressActivity
                | Self::Menu
        )
    }
}

/// One icon's Material Symbols glyph and whether it uses the filled face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MaterialGlyph {
    pub(crate) symbol: MaterialSymbol,
    pub(crate) filled: bool,
}

impl MaterialGlyph {
    const fn outlined(symbol: MaterialSymbol) -> Self {
        Self { symbol, filled: false }
    }

    const fn filled(symbol: MaterialSymbol) -> Self {
        Self { symbol, filled: true }
    }

    const fn default_for(symbol: MaterialSymbol) -> Self {
        Self { symbol, filled: symbol.filled() }
    }
}

/// Recognizable action/status icons used across widgets and pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    /// Play triangle.
    Play,
    /// Two pause bars.
    Pause,
    /// Skip to next track.
    Next,
    /// Previous track.
    Previous,
    /// Shuffle.
    Shuffle,
    /// Repeat all.
    Repeat,
    /// Repeat one track.
    RepeatOne,
    /// Heart outline.
    Heart,
    /// Filled heart (liked).
    HeartFilled,
    /// Thumbs down.
    ThumbDown,
    /// Lyrics / text lines.
    Lyrics,
    /// Queue / up next.
    Queue,
    /// Crescent moon (sleep timer).
    Moon,
    /// Speaker with sound waves.
    Volume,
    /// Speaker with one wave.
    VolumeLow,
    /// Muted speaker.
    VolumeMute,
    /// Overflow (three dots).
    More,
    /// Search magnifier.
    Search,
    /// Plus.
    Plus,
    /// Trash / remove.
    Trash,
    /// Close (X).
    Close,
    /// Check mark.
    Check,
    /// Left chevron.
    ChevronLeft,
    /// Right chevron.
    ChevronRight,
    /// Retry / refresh arrow.
    Retry,
    /// Warning triangle.
    Warning,
    /// Home.
    Home,
    /// Explore (compass).
    Explore,
    /// Library (stacked squares).
    Library,
    /// History clock.
    History,
    /// Settings gear.
    Settings,
    /// Artist (person).
    Artist,
    /// Album (disc).
    Album,
    /// Playlist (lines + note).
    Playlist,
    /// Drag handle (six dots).
    Drag,
    /// Arrow up.
    ArrowUp,
    /// Arrow down.
    ArrowDown,
    /// Information.
    Info,
    /// Pin.
    Pin,
    /// Equalizer bars (playing indicator).
    Equalizer,
    /// Open in window / external.
    External,
    /// Lock.
    Lock,
    /// Spinner-like buffering arcs.
    Buffering,
    /// Minimize window (horizontal line).
    Minimize,
    /// Maximize window (square outline).
    Maximize,
    /// Quick preview (headphones).
    Preview,
    /// Loading spinner (still three-quarter arc).
    Spinner,
    /// Thumb up, outlined: "more like this" not chosen.
    ThumbUp,
    /// Thumb up, filled: "more like this" chosen.
    ThumbUpFilled,
    /// Thumb down, filled: "not for me" chosen.
    ThumbDownFilled,
    /// Four tiles.
    Grid,
    /// Rows with a picture each (list view).
    Rows,
    /// Three lines (sidebar toggle).
    Menu,
    /// Outlined circle with a slash ("Not interested").
    NotInterested,
}

impl Icon {
    /// Every public icon variant (for coverage tests and contact sheets).
    pub const ALL: [Self; 54] = [
        Self::Play,
        Self::Pause,
        Self::Next,
        Self::Previous,
        Self::Shuffle,
        Self::Repeat,
        Self::RepeatOne,
        Self::Heart,
        Self::HeartFilled,
        Self::ThumbDown,
        Self::Lyrics,
        Self::Queue,
        Self::Moon,
        Self::Volume,
        Self::VolumeLow,
        Self::VolumeMute,
        Self::More,
        Self::Search,
        Self::Plus,
        Self::Trash,
        Self::Close,
        Self::Check,
        Self::ChevronLeft,
        Self::ChevronRight,
        Self::Retry,
        Self::Warning,
        Self::Home,
        Self::Explore,
        Self::Library,
        Self::History,
        Self::Settings,
        Self::Artist,
        Self::Album,
        Self::Playlist,
        Self::Drag,
        Self::ArrowUp,
        Self::ArrowDown,
        Self::Info,
        Self::Pin,
        Self::Equalizer,
        Self::External,
        Self::Lock,
        Self::Buffering,
        Self::Minimize,
        Self::Maximize,
        Self::Preview,
        Self::Spinner,
        Self::ThumbUp,
        Self::ThumbUpFilled,
        Self::ThumbDownFilled,
        Self::Grid,
        Self::Rows,
        Self::Menu,
        Self::NotInterested,
    ];

    /// The Material Symbols glyph and face that draw this icon.
    pub(crate) const fn material(self) -> MaterialGlyph {
        use MaterialGlyph as G;
        use MaterialSymbol as S;
        match self {
            Self::Play => G::default_for(S::PlayArrow),
            Self::Pause => G::default_for(S::Pause),
            Self::Next => G::default_for(S::SkipNext),
            Self::Previous => G::default_for(S::SkipPrevious),
            Self::Shuffle => G::default_for(S::Shuffle),
            Self::Repeat => G::default_for(S::Repeat),
            Self::RepeatOne => G::default_for(S::RepeatOne),
            Self::Heart => G::outlined(S::Favorite),
            Self::HeartFilled => G::filled(S::Favorite),
            Self::ThumbDown => G::outlined(S::ThumbDown),
            Self::ThumbDownFilled => G::filled(S::ThumbDown),
            Self::ThumbUp => G::outlined(S::ThumbUp),
            Self::ThumbUpFilled => G::filled(S::ThumbUp),
            Self::Lyrics => G::default_for(S::Lyrics),
            Self::Queue => G::default_for(S::QueueMusic),
            Self::Moon => G::default_for(S::DarkMode),
            Self::Volume => G::default_for(S::VolumeUp),
            Self::VolumeLow => G::default_for(S::VolumeDown),
            Self::VolumeMute => G::default_for(S::VolumeOff),
            Self::More => G::default_for(S::MoreVert),
            Self::Search => G::default_for(S::Search),
            Self::Plus => G::default_for(S::Add),
            Self::Trash => G::default_for(S::Delete),
            Self::Close => G::default_for(S::Close),
            Self::Check => G::default_for(S::Check),
            Self::ChevronLeft => G::default_for(S::ChevronLeft),
            Self::ChevronRight => G::default_for(S::ChevronRight),
            Self::Retry => G::default_for(S::Refresh),
            Self::Warning => G::default_for(S::Warning),
            Self::Home => G::default_for(S::Home),
            Self::Explore => G::default_for(S::Explore),
            Self::Library => G::default_for(S::LibraryMusic),
            Self::History => G::default_for(S::History),
            Self::Settings => G::default_for(S::Settings),
            Self::Artist => G::default_for(S::Person),
            Self::Album => G::default_for(S::Album),
            Self::Playlist => G::default_for(S::PlaylistPlay),
            Self::Drag => G::default_for(S::DragIndicator),
            Self::ArrowUp => G::default_for(S::ArrowUpward),
            Self::ArrowDown => G::default_for(S::ArrowDownward),
            Self::Info => G::default_for(S::Info),
            Self::Pin => G::default_for(S::PushPin),
            Self::Equalizer => G::default_for(S::Equalizer),
            Self::External => G::default_for(S::OpenInNew),
            Self::Lock => G::default_for(S::Lock),
            Self::Buffering => G::default_for(S::ProgressActivity),
            Self::Minimize => G::default_for(S::Remove),
            Self::Maximize => G::default_for(S::CropSquare),
            Self::Preview => G::default_for(S::Headphones),
            Self::Spinner => G::default_for(S::ProgressActivity),
            Self::Grid => G::default_for(S::GridView),
            Self::Rows => G::default_for(S::ViewList),
            Self::Menu => G::default_for(S::Menu),
            Self::NotInterested => G::default_for(S::Block),
        }
    }
}

/// Paints a Material Symbols glyph centred inside `rect` using `color`.
pub(crate) fn paint_glyph(
    painter: &Painter,
    rect: Rect,
    symbol: MaterialSymbol,
    filled: bool,
    color: Color32,
) {
    let side = rect.width().min(rect.height());
    if side <= 0.0 || color.a() == 0 {
        return;
    }
    ensure_icon_fonts(painter.ctx());
    let font = FontId::new(side, icon_family(filled));
    painter.text(rect.center(), Align2::CENTER_CENTER, symbol.code_point(), font, color);
}

/// Paints `icon` centred inside `rect` using `color`.
pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let glyph = icon.material();
    paint_glyph(painter, rect, glyph.symbol, glyph.filled, color);
}

/// A small icon-sized square inside `rect` for callers that want padding.
pub fn icon_rect(rect: Rect) -> Rect {
    let side = rect.width().min(rect.height());
    Rect::from_center_size(rect.center(), Vec2::splat(side))
}

/// Creates a point in a normalized 0..1 box inside `rect` (for custom drawings).
pub fn unit_point(rect: Rect, x: f32, y: f32) -> Pos2 {
    pos2(rect.left() + rect.width() * x, rect.top() + rect.height() * y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, RawInput, Rect, Shape, pos2};

    fn frame(ctx: &Context, rect: Rect, icon: Icon, color: Color32) -> egui::FullOutput {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(200.0, 200.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            paint_icon(ui.painter(), rect, icon, color);
        });
        output.textures_delta.clear();
        output
    }

    fn glyphs(shapes: &[egui::epaint::ClippedShape]) -> Vec<(char, egui::FontFamily, Color32)> {
        fn walk(shape: &Shape, out: &mut Vec<(char, egui::FontFamily, Color32)>) {
            match shape {
                Shape::Text(text) => {
                    let family = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|section| section.format.font_id.family.clone())
                        .unwrap_or_default();
                    let color = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|section| section.format.color)
                        .unwrap_or(text.fallback_color);
                    for ch in text.galley.text().chars() {
                        out.push((ch, family.clone(), color));
                    }
                }
                Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn every_icon_maps_to_a_bundled_material_symbol_with_its_glyph() {
        let ctx = Context::default();
        ensure_icon_fonts(&ctx);
        for icon in Icon::ALL {
            let glyph = icon.material();
            assert!(MaterialSymbol::ALL.contains(&glyph.symbol), "{icon:?}");
            assert_ne!(glyph.symbol.code_point(), '\0', "{icon:?}");
            for filled in [false, true] {
                let font = FontId::new(24.0, icon_family(filled));
                assert!(
                    ctx.fonts_mut(|fonts| fonts.has_glyph(&font, glyph.symbol.code_point())),
                    "{icon:?} -> {:?} missing from {} face",
                    glyph.symbol,
                    if filled { "filled" } else { "outlined" }
                );
            }
        }
        for symbol in MaterialSymbol::ALL {
            for filled in [false, true] {
                let font = FontId::new(24.0, icon_family(filled));
                assert!(
                    ctx.fonts_mut(|fonts| fonts.has_glyph(&font, symbol.code_point())),
                    "{symbol:?} missing from {} face",
                    if filled { "filled" } else { "outlined" }
                );
            }
        }
    }

    #[test]
    fn painting_uses_the_icon_family_with_the_requested_colour_and_centred_size() {
        let ctx = Context::default();
        let rect = Rect::from_center_size(pos2(100.0, 100.0), Vec2::splat(24.0));
        let color = Color32::from_rgb(0xff, 0x00, 0x00);
        let output = frame(&ctx, rect, Icon::Play, color);
        let painted = glyphs(&output.shapes);
        assert_eq!(painted.len(), 1, "{painted:?}");
        let (ch, family, ink) = &painted[0];
        assert_eq!(*ch, Icon::Play.material().symbol.code_point());
        assert_eq!(*family, icon_family(Icon::Play.material().filled));
        assert_eq!(*ink, color);

        // The text layout box is square and centred on the requested rect.
        let mut bounds = None;
        fn find(shape: &Shape, bounds: &mut Option<Rect>) {
            match shape {
                Shape::Text(text) => {
                    *bounds = Some(Rect::from_min_size(text.pos, text.galley.size()));
                }
                Shape::Vec(shapes) => shapes.iter().for_each(|shape| find(shape, bounds)),
                _ => {}
            }
        }
        for clipped in &output.shapes {
            find(&clipped.shape, &mut bounds);
        }
        let bounds = bounds.expect("icon text");
        assert!((bounds.center().x - rect.center().x).abs() < 0.01, "{bounds:?}");
        assert!((bounds.center().y - rect.center().y).abs() < 0.01, "{bounds:?}");
        assert!((bounds.width() - rect.width()).abs() < 0.01, "{bounds:?}");
    }

    #[test]
    fn outlined_and_filled_states_use_different_faces() {
        for (outline, filled) in [
            (Icon::Heart, Icon::HeartFilled),
            (Icon::ThumbUp, Icon::ThumbUpFilled),
            (Icon::ThumbDown, Icon::ThumbDownFilled),
        ] {
            let a = outline.material();
            let b = filled.material();
            assert_eq!(a.symbol, b.symbol, "state pair must share a symbol");
            assert!(!a.filled && b.filled, "{outline:?} vs {filled:?}");
        }
    }

    #[test]
    fn zero_sized_rects_and_transparent_colours_paint_nothing() {
        let ctx = Context::default();
        let empty = frame(
            &ctx,
            Rect::from_center_size(pos2(10.0, 10.0), Vec2::ZERO),
            Icon::Play,
            Color32::WHITE,
        );
        assert!(glyphs(&empty.shapes).is_empty());
        let transparent = frame(
            &ctx,
            Rect::from_center_size(pos2(100.0, 100.0), Vec2::splat(24.0)),
            Icon::Play,
            Color32::TRANSPARENT,
        );
        assert!(glyphs(&transparent.shapes).is_empty());
    }
}
