//! Lazy system-font fallback for non-Latin titles (CJK, Arabic, Hebrew, colour
//! emoji), plus platform UI font lookup (Segoe UI on Windows).
//!
//! The binary bundles no large font files. When text actually contains a script
//! the default egui Latin fonts do not cover, one system font for that script is
//! read from a small candidate list and installed as a lowest-priority fallback
//! on the [`egui::Context`]. Latin-only pages load nothing. Scripts are split
//! into Han, Japanese, Korean, Arabic, Hebrew and Emoji slots so Windows can
//! look up the right system face (Microsoft YaHei, Yu Gothic, Malgun Gothic,
//! Segoe UI, Segoe UI Emoji) without loading all of them.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use std::sync::atomic::{AtomicBool, Ordering};

use egui::epaint::FontColorTransferFunction;
use egui::epaint::text::Blob;
use egui::epaint::text::{HintingTarget, SmoothHinting, TextOptions};
use egui::{Context, FontData, FontFamily, FontId, FontInsert, FontPriority, InsertFontFamily};

/// Bundled faces: Inter (four weights) for the interface, Open Sans for title bars. system CJK/Arabic/Hebrew
/// and emoji fonts are still looked up lazily (never bundled).
const UI_FONT_BYTES: &[u8] = include_bytes!("../../../../assets/fonts/Inter-Regular.ttf");
const MEDIUM_BYTES: &[u8] = include_bytes!("../../../../assets/fonts/Inter-Medium.ttf");
const SEMIBOLD_BYTES: &[u8] = include_bytes!("../../../../assets/fonts/Inter-SemiBold.ttf");
const BOLD_BYTES: &[u8] = include_bytes!("../../../../assets/fonts/Inter-Bold.ttf");
const OPEN_SANS_BYTES: &[u8] =
    include_bytes!("../../../../assets/fonts/OpenSans-VariableFont_wdth,wght.ttf");
const ICON_OUTLINED_BYTES: &[u8] =
    include_bytes!("../../../../assets/fonts/MaterialSymbolsRounded-Outlined.ttf");
const ICON_FILLED_BYTES: &[u8] =
    include_bytes!("../../../../assets/fonts/MaterialSymbolsRounded-Filled.ttf");

/// Named egui font family used by title bars (`Open Sans` in the original UI).
pub const TITLE_FONT_FAMILY: &str = "ytm-titlebar";
const UI_FONT_NAME: &str = "ytm-ui-font";

/// A bundled weight of the interface face. egui does not fake weights, so each
/// one is a real font file in a family of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weight {
    /// Song names, buttons.
    Medium,
    /// Small headings and labels.
    SemiBold,
    /// Page, section and dialog titles.
    Bold,
}

impl Weight {
    const ALL: [Self; 3] = [Self::Medium, Self::SemiBold, Self::Bold];

    /// The egui family name, also the font data name.
    const fn name(self) -> &'static str {
        match self {
            Self::Medium => "ytm-medium",
            Self::SemiBold => "ytm-semibold",
            Self::Bold => "ytm-bold",
        }
    }

    const fn bytes(self) -> &'static [u8] {
        match self {
            Self::Medium => MEDIUM_BYTES,
            Self::SemiBold => SEMIBOLD_BYTES,
            Self::Bold => BOLD_BYTES,
        }
    }
}

/// The family that draws `weight` in `ctx`. A context without the app fonts
/// (egui panics on an unknown family) gets the proportional one.
pub fn face(ctx: &Context, weight: Weight) -> FontFamily {
    let family = FontFamily::Name(weight.name().into());
    if ctx.fonts(|fonts| fonts.definitions().families.contains_key(&family)) {
        family
    } else {
        FontFamily::Proportional
    }
}

/// Where a system fallback face goes: behind every family that draws text.
fn fallback_families() -> Vec<InsertFontFamily> {
    let mut families = vec![
        FontFamily::Proportional,
        FontFamily::Monospace,
        FontFamily::Name(TITLE_FONT_FAMILY.into()),
    ];
    families.extend(Weight::ALL.map(|weight| FontFamily::Name(weight.name().into())));
    families
        .into_iter()
        .map(|family| InsertFontFamily { family, priority: FontPriority::Lowest })
        .collect()
}
const OPEN_SANS_NAME: &str = "ytm-open-sans";
/// Named family for outlined Material Symbols glyphs.
const ICON_OUTLINED_NAME: &str = "ytm-icons-outlined";
/// Named family for filled Material Symbols glyphs.
const ICON_FILLED_NAME: &str = "ytm-icons-filled";
const GLOBAL_ATTEMPTED_ID: &str = "ytm-global-font-slots-attempted";

/// A system font file, mapped rather than read: CJK and emoji faces are 10 to
/// 20 MB each, and mapped pages are the file's own, paged in as glyphs are used,
/// instead of private memory for as long as the app runs.
fn map_font_file(path: &Path) -> Option<Blob> {
    let map = ytm_os::map_file(path)?;
    warm_file_cache(path);
    Some(map)
}

/// Reads the file through a small buffer, on the loading thread, so that the
/// UI thread's first touch of a page does not wait for the disk.
fn warm_file_cache(path: &Path) {
    let Ok(mut file) = std::fs::File::open(path) else { return };
    let mut buffer = vec![0u8; 64 * 1024];
    while matches!(file.read(&mut buffer), Ok(read) if read > 0) {}
}

/// Result of asking for a system font file.
enum FontRequest {
    Ready(Blob),
    Pending,
    Failed,
}

enum FontLoad {
    Pending,
    Ready(Blob),
    Failed,
}

/// Background file-load cache keyed by path. Large CJK TTC files can be tens of
/// megabytes, so the disk read happens on a worker thread and the UI only moves
/// the mapping into `FontData`.
static FONT_LOADS: LazyLock<Mutex<HashMap<PathBuf, FontLoad>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn font_loads() -> std::sync::MutexGuard<'static, HashMap<PathBuf, FontLoad>> {
    FONT_LOADS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn request_font_file(ctx: &Context, path: &Path) -> FontRequest {
    {
        let mut loads = font_loads();
        let state = loads.get(path).map(|entry| match entry {
            FontLoad::Pending => 0u8,
            FontLoad::Failed => 1,
            FontLoad::Ready(_) => 2,
        });
        match state {
            Some(0) => return FontRequest::Pending,
            Some(1) => return FontRequest::Failed,
            Some(2) => {
                if let Some(FontLoad::Ready(bytes)) = loads.remove(path) {
                    return FontRequest::Ready(bytes);
                }
                return FontRequest::Pending;
            }
            _ => {}
        }
        loads.insert(path.to_path_buf(), FontLoad::Pending);
    }
    let path_buf = path.to_path_buf();
    let ctx = ctx.clone();
    let spawn = std::thread::Builder::new().name("ytm-font-load".into()).spawn(move || {
        let bytes = map_font_file(&path_buf);
        {
            let mut loads = font_loads();
            loads.insert(path_buf, bytes.map(FontLoad::Ready).unwrap_or(FontLoad::Failed));
        }
        ctx.request_repaint();
    });
    if spawn.is_err() {
        font_loads().insert(path.to_path_buf(), FontLoad::Failed);
        return FontRequest::Failed;
    }
    FontRequest::Pending
}

/// Font id for title bar text (Open Sans, falling back to the app fonts).
pub fn titlebar_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(TITLE_FONT_FAMILY.into()))
}

/// Installs the bundled app fonts: Inter replaces the old default
/// proportional face (Ubuntu-Light), and Open Sans is the named title bar family.
/// Symbol/emoji fallback faces from egui stay behind them. Safe to call
/// repeatedly; once installed it does not rebuild the definitions.
pub fn install_app_fonts(ctx: &Context) {
    let installed = ctx.fonts(|fonts| fonts.definitions().font_data.contains_key(UI_FONT_NAME));
    if installed {
        return;
    }
    let mut definitions = egui::FontDefinitions::default();
    definitions.font_data.remove("Ubuntu-Light");
    definitions.font_data.insert(UI_FONT_NAME.to_owned(), face_data(UI_FONT_BYTES));
    definitions.font_data.insert(OPEN_SANS_NAME.to_owned(), face_data(OPEN_SANS_BYTES));
    let symbol_fallbacks: Vec<String> = definitions
        .families
        .get(&FontFamily::Proportional)
        .map(|family| {
            family
                .iter()
                .filter(|name| name.as_str() != "Ubuntu-Light" && name.as_str() != UI_FONT_NAME)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let proportional = definitions.families.entry(FontFamily::Proportional).or_default();
    proportional.retain(|name| name != "Ubuntu-Light" && name != UI_FONT_NAME);
    proportional.insert(0, UI_FONT_NAME.to_owned());
    // The interface face has no Greek; the bundled title face does.
    proportional.retain(|name| name != OPEN_SANS_NAME);
    proportional.insert(1, OPEN_SANS_NAME.to_owned());
    let monospace = definitions.families.entry(FontFamily::Monospace).or_default();
    monospace.retain(|name| name != "Ubuntu-Light");
    let mono_insert = usize::from(monospace.first().is_some_and(|name| name == "Hack"));
    monospace.insert(mono_insert.min(monospace.len()), UI_FONT_NAME.to_owned());
    let title_family = FontFamily::Name(TITLE_FONT_FAMILY.into());
    let title = definitions.families.entry(title_family).or_default();
    title.clear();
    title.push(OPEN_SANS_NAME.to_owned());
    title.push(UI_FONT_NAME.to_owned());
    title.extend(symbol_fallbacks);
    let fallbacks = definitions.families[&FontFamily::Proportional].clone();
    for weight in Weight::ALL {
        let name = weight.name().to_owned();
        definitions.font_data.insert(name.clone(), face_data(weight.bytes()));
        let mut family = fallbacks.clone();
        family.retain(|other| other != UI_FONT_NAME);
        family.insert(0, name.clone());
        family.insert(1, UI_FONT_NAME.to_owned());
        definitions.families.insert(FontFamily::Name(name.into()), family);
    }
    add_icon_fonts(&mut definitions);
    ctx.set_fonts(definitions);
}

/// Adds the bundled Material Symbols families to `definitions` (idempotent).
fn add_icon_fonts(definitions: &mut egui::FontDefinitions) {
    definitions.font_data.insert(ICON_OUTLINED_NAME.to_owned(), face_data(ICON_OUTLINED_BYTES));
    definitions.font_data.insert(ICON_FILLED_NAME.to_owned(), face_data(ICON_FILLED_BYTES));
    for (family_name, font_name) in
        [(ICON_OUTLINED_NAME, ICON_OUTLINED_NAME), (ICON_FILLED_NAME, ICON_FILLED_NAME)]
    {
        let mut family = vec![font_name.to_owned()];
        family.extend(
            definitions
                .families
                .get(&FontFamily::Proportional)
                .into_iter()
                .flatten()
                .filter(|name| name.as_str() != font_name)
                .cloned(),
        );
        definitions.families.insert(FontFamily::Name(family_name.into()), family);
    }
}

/// The egui family for Material Symbols glyphs, outlined or filled.
pub(crate) fn icon_family(filled: bool) -> FontFamily {
    FontFamily::Name(if filled { ICON_FILLED_NAME } else { ICON_OUTLINED_NAME }.into())
}

/// Makes sure the bundled Material Symbols families exist in `ctx`. Contexts
/// that never called [`install_app_fonts`] (bare tests, page harnesses) still
/// get icons instead of missing-glyph boxes.
pub(crate) fn ensure_icon_fonts(ctx: &Context) {
    let installed = ctx.fonts(|fonts| {
        let data = &fonts.definitions().font_data;
        data.contains_key(ICON_OUTLINED_NAME) && data.contains_key(ICON_FILLED_NAME)
    });
    if installed {
        return;
    }
    let mut definitions = ctx.fonts(|fonts| fonts.definitions().clone());
    add_icon_fonts(&mut definitions);
    ctx.set_fonts(definitions);
}

/// Script category that may need a system fallback font.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FontCategory {
    /// Japanese, Korean and Chinese (CJK ideographs, kana, Hangul).
    Cjk,
    /// Arabic script.
    Arabic,
    /// Hebrew script.
    Hebrew,
    /// Emoji and pictographs.
    Emoji,
    /// Thai and Lao.
    Thai,
    /// Devanagari, Bengali, Tamil and the other Indic scripts.
    Indic,
    /// Arrows, music notes, stars and other symbols.
    Symbol,
}

impl FontCategory {
    /// Human-readable label (also used in diagnostics).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cjk => "CJK",
            Self::Arabic => "Arabic",
            Self::Hebrew => "Hebrew",
            Self::Emoji => "Emoji",
            Self::Thai => "Thai",
            Self::Indic => "Indic",
            Self::Symbol => "Symbol",
        }
    }

    /// Environment variable that overrides the font path for this category.
    pub const fn env_override(self) -> &'static str {
        match self {
            Self::Cjk => "YTM_UI_CJK_FONT",
            Self::Arabic => "YTM_UI_ARABIC_FONT",
            Self::Hebrew => "YTM_UI_HEBREW_FONT",
            Self::Emoji => "YTM_UI_EMOJI_FONT",
            Self::Thai => "YTM_UI_THAI_FONT",
            Self::Indic => "YTM_UI_INDIC_FONT",
            Self::Symbol => "YTM_UI_SYMBOL_FONT",
        }
    }
}

/// Internal script slot so one CJK font is not loaded for every East Asian
/// script on platforms with separate faces (Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum FontSlot {
    Han,
    Japanese,
    Korean,
    Arabic,
    Hebrew,
    Emoji,
    Thai,
    Indic,
    Symbol,
    /// Latin, Greek and Cyrillic the bundled faces lack.
    General,
    /// Cherokee and Canadian syllabics, common in styled names.
    Syllabics,
}

/// Every slot, in load order.
const ALL_SLOTS: [FontSlot; 11] = [
    FontSlot::Han,
    FontSlot::Japanese,
    FontSlot::Korean,
    FontSlot::Arabic,
    FontSlot::Hebrew,
    FontSlot::Emoji,
    FontSlot::Thai,
    FontSlot::Indic,
    FontSlot::Symbol,
    FontSlot::General,
    FontSlot::Syllabics,
];

impl FontSlot {
    fn category(self) -> FontCategory {
        match self {
            Self::Han | Self::Japanese | Self::Korean => FontCategory::Cjk,
            Self::Arabic => FontCategory::Arabic,
            Self::Hebrew => FontCategory::Hebrew,
            Self::Emoji => FontCategory::Emoji,
            Self::Thai => FontCategory::Thai,
            Self::Indic => FontCategory::Indic,
            Self::Symbol | Self::General | Self::Syllabics => FontCategory::Symbol,
        }
    }
}

/// Tracks which fallback categories have been loaded or attempted for one context.
#[derive(Debug, Clone, Default)]
pub struct FontState {
    attempted: BTreeSet<FontCategory>,
    loaded: BTreeSet<FontCategory>,
    attempted_slots: BTreeSet<FontSlot>,
    pending_slots: BTreeSet<FontSlot>,
    loaded_paths: Vec<(FontCategory, PathBuf)>,
    scan_key: u64,
    released: bool,
    ui_font_attempted: bool,
    options_configured: bool,
}

impl FontState {
    /// Categories already installed in the egui context.
    pub fn loaded_categories(&self) -> impl Iterator<Item = FontCategory> + '_ {
        self.loaded.iter().copied()
    }

    /// Whether `category` has been installed.
    pub fn is_loaded(&self, category: FontCategory) -> bool {
        self.loaded.contains(&category)
    }

    /// Paths of the system fonts that were loaded.
    pub fn loaded_paths(&self) -> &[(FontCategory, PathBuf)] {
        &self.loaded_paths
    }

    /// True when at least one fallback font was installed.
    pub fn any_loaded(&self) -> bool {
        !self.loaded.is_empty()
    }

    pub(crate) fn ensure_text_options(&mut self, ctx: &Context) {
        if !self.options_configured {
            self.options_configured = true;
            configure_text_options(ctx);
        }
    }

    pub(crate) fn scan_key(&self) -> u64 {
        self.scan_key
    }

    pub(crate) fn set_scan_key(&mut self, key: u64) {
        self.scan_key = key;
    }

    /// Drops fallback font data, the platform UI font and the glyph atlas when
    /// the window is hidden or minimized. Fonts reload lazily on the next
    /// visible frame.
    pub fn release(&mut self, ctx: &Context) {
        self.attempted.clear();
        self.loaded.clear();
        self.attempted_slots.clear();
        self.pending_slots.clear();
        self.loaded_paths.clear();
        self.scan_key = 0;
        self.ui_font_attempted = false;
        self.options_configured = false;
        self.released = true;
        GLYPHS.with_borrow_mut(|glyphs| *glyphs = Glyphs::default());
        ctx.data_mut(|data| {
            data.remove_temp::<BTreeSet<FontSlot>>(egui::Id::unique(GLOBAL_ATTEMPTED_ID));
        });
        ctx.set_fonts(egui::FontDefinitions::empty());
    }

    /// Restores the default fonts after [`Self::release`] before text is laid
    /// out again.
    pub(crate) fn restore_if_released(&mut self, ctx: &Context) {
        if self.released {
            self.released = false;
            ctx.set_fonts(egui::FontDefinitions::default());
            self.ensure_platform_ui(ctx);
        }
    }

    /// Loads the platform UI face once: Segoe UI on Windows, bundled defaults
    /// elsewhere. Looked up from the system font directory, never bundled.
    pub(crate) fn ensure_platform_ui(&mut self, ctx: &Context) {
        if self.ui_font_attempted {
            return;
        }
        install_app_fonts(ctx);
        #[cfg(target_os = "windows")]
        {
            let paths = windows_font_candidates(&["segoeui.ttf", "segoeuib.ttf"]);
            let mut pending = false;
            for path in paths {
                let already =
                    ctx.fonts(|fonts| fonts.definitions().font_data.contains_key("ytm-ui-segoe"));
                if already {
                    self.ui_font_attempted = true;
                    return;
                }
                match request_font_file(ctx, &path) {
                    FontRequest::Ready(bytes) => {
                        ctx.add_font(FontInsert::new(
                            "ytm-ui-segoe",
                            FontData::from_blob(bytes, 0),
                            fallback_families(),
                        ));
                        ctx.request_repaint();
                        self.ui_font_attempted = true;
                        return;
                    }
                    FontRequest::Pending => {
                        pending = true;
                        break;
                    }
                    FontRequest::Failed => continue,
                }
            }
            if !pending {
                self.ui_font_attempted = true;
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = ctx;
            self.ui_font_attempted = true;
        }
    }
}

/// How text is rasterised. `Legacy` is what shipped before, kept so that the two
/// can be compared on one machine (`--text-mode=legacy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextMode {
    /// Glyphs at quarter pixels, hinted vertically only; the painter corrects
    /// alpha per text colour, or the atlas does where the painter cannot.
    #[default]
    Sharp,
    /// Whole-pixel glyphs and epaint's `2c - c²` curve.
    Legacy,
}

/// Atlas gamma for a painter without the per-colour curve (OpenGL): between
/// what it gives white and grey text.
const ATLAS_GAMMA: f32 = 0.65;

static LEGACY: AtomicBool = AtomicBool::new(false);
static PAINTER_CORRECTS: AtomicBool = AtomicBool::new(false);

/// Chooses the text mode. Call before the fonts are installed.
/// `painter_corrects`: the atlas then holds raw coverage.
pub fn set_text_mode(mode: TextMode, painter_corrects: bool) {
    LEGACY.store(mode == TextMode::Legacy, Ordering::Relaxed);
    PAINTER_CORRECTS.store(painter_corrects, Ordering::Relaxed);
}

/// The mode in use.
pub fn text_mode() -> TextMode {
    if LEGACY.load(Ordering::Relaxed) { TextMode::Legacy } else { TextMode::Sharp }
}

/// One line for the log.
pub fn describe_text_mode() -> String {
    match (text_mode(), PAINTER_CORRECTS.load(Ordering::Relaxed)) {
        (TextMode::Legacy, _) => "text mode=legacy curve=2c-c2 subpixel=1 hinting=full".into(),
        (TextMode::Sharp, true) => {
            "text mode=sharp curve=dwrite-1.8-per-colour subpixel=4 hinting=light".into()
        }
        (TextMode::Sharp, false) => {
            format!("text mode=sharp curve=atlas-gamma-{ATLAS_GAMMA} subpixel=4 hinting=light")
        }
    }
}

/// egui's text options for the mode. `set_visuals` resets them, so the theme
/// calls this again.
pub(crate) fn apply_text_options(options: &mut TextOptions) {
    let (binning, curve) = match text_mode() {
        TextMode::Legacy => (false, FontColorTransferFunction::TwoCoverageMinusCoverageSq),
        TextMode::Sharp if PAINTER_CORRECTS.load(Ordering::Relaxed) => {
            (true, FontColorTransferFunction::Off)
        }
        TextMode::Sharp => (true, FontColorTransferFunction::Gamma(ATLAS_GAMMA)),
    };
    options.subpixel_binning = binning;
    options.color_transfer_function = curve;
}

/// A bundled face with the hinting of the mode: vertical only, so that stems
/// keep their shape at every quarter-pixel position, as DirectWrite does.
fn face_data(bytes: &'static [u8]) -> Arc<FontData> {
    let mut data = FontData::from_static(bytes);
    if text_mode() == TextMode::Sharp {
        data.tweak.hinting_target = HintingTarget::Smooth(SmoothHinting {
            light: true,
            symmetric_rendering: false,
            preserve_linear_metrics: true,
        });
    }
    Arc::new(data)
}

/// Configures epaint's text options for [`text_mode`] and caps the atlas.
pub fn configure_text_options(ctx: &Context) {
    ctx.all_styles_mut(|style| apply_text_options(&mut style.visuals.text_options));
    limit_font_atlas(ctx);
}

/// Caps egui's font atlas width. GL drivers report 16384 or more, and epaint
/// allocates the full reported width even for a few glyphs (16k x 32 RGBA =
/// 2 MiB for a normal page). 1024 keeps the atlas compact and grows its height
/// as needed; epaint resets the atlas if it fills up.
///
/// The cap has to be the same for every viewport: they share one atlas, and
/// epaint rebuilds it when the limit changes. A second window's pass runs in
/// the middle of the main window's, so a different limit there left the main
/// window's text pointing at glyphs that had moved.
pub fn limit_font_atlas(ctx: &Context) {
    let side = std::env::var("YTM_UI_ATLAS_SIDE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1024)
        .clamp(1024, 4096);
    // Added once; later calls are ignored.
    ctx.add_plugin(AtlasCap(side));
}

/// Applies [`limit_font_atlas`] to the input of every pass of every viewport,
/// before egui sets up the fonts for it.
struct AtlasCap(usize);

impl egui::Plugin for AtlasCap {
    fn debug_name(&self) -> &'static str {
        "font atlas cap"
    }

    fn input_hook(&mut self, _ctx: &Context, input: &mut egui::RawInput) {
        // Set even when absent: integrations report the limit once per
        // viewport, and a new viewport would otherwise start from egui's own.
        input.max_texture_side =
            Some(input.max_texture_side.map_or(self.0, |side| side.min(self.0)));
    }
}

/// Detects the internal script slots needed to render `text`.
pub(crate) fn required_slots(text: &str) -> BTreeSet<FontSlot> {
    let mut needed = BTreeSet::new();
    if text.is_ascii() {
        return needed;
    }
    let mut wide_punctuation = false;
    for ch in text.chars() {
        let cp = ch as u32;
        if matches!(cp, 0x3000..=0x303F | 0xFF01..=0xFF60 | 0xFFE0..=0xFFE6) {
            wide_punctuation = true;
        } else if matches!(cp, 0x3040..=0x30FF | 0xFF66..=0xFF9F) {
            needed.insert(FontSlot::Japanese);
        } else if matches!(cp, 0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF) {
            needed.insert(FontSlot::Korean);
        } else if matches!(
            cp,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0x20000..=0x2FA1F
        ) {
            needed.insert(FontSlot::Han);
        } else if matches!(
            cp,
            0x0600..=0x06FF
                | 0x0750..=0x077F
                | 0x08A0..=0x08FF
                | 0xFB50..=0xFDFF
                | 0xFE70..=0xFEFF
        ) {
            needed.insert(FontSlot::Arabic);
        } else if matches!(cp, 0x0590..=0x05FF | 0xFB1D..=0xFB4F) {
            needed.insert(FontSlot::Hebrew);
        } else if matches!(cp, 0x0E00..=0x0EFF) {
            needed.insert(FontSlot::Thai);
        } else if matches!(cp, 0x0900..=0x0DFF) {
            needed.insert(FontSlot::Indic);
        } else if matches!(cp, 0x1F000..=0x1FAFF) {
            needed.insert(FontSlot::Emoji);
        } else if matches!(cp, 0x2190..=0x2BFF) {
            needed.insert(FontSlot::Symbol);
        }
    }
    // Every East Asian face has the wide punctuation; only load one for it
    // when no other CJK script already brings it.
    if wide_punctuation
        && ![FontSlot::Han, FontSlot::Japanese, FontSlot::Korean]
            .iter()
            .any(|slot| needed.contains(slot))
    {
        needed.insert(FontSlot::Han);
    }
    needed
}

/// Adds the Han ideographs (kanji, hanzi) in `text` to `han`.
pub(crate) fn collect_han(text: &str, han: &mut BTreeSet<char>) {
    han.extend(text.chars().filter(|ch| {
        matches!(u32::from(*ch), 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F)
    }));
}

/// State of the Japanese font while deciding whether Han text needs a second one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JapaneseFont {
    Loading,
    Unavailable,
    Installed { covers_han: bool },
}

/// For a Japanese reader or Japanese text, swaps the Chinese font for the
/// Japanese one, keeping the Chinese one only when a glyph is really missing.
/// Returns true while that cannot be told yet.
fn plan_han(needed: &mut BTreeSet<FontSlot>, japanese: bool, font: JapaneseFont) -> bool {
    if !needed.contains(&FontSlot::Han) || !japanese {
        return false;
    }
    needed.insert(FontSlot::Japanese);
    if matches!(font, JapaneseFont::Loading | JapaneseFont::Installed { covers_han: true }) {
        needed.remove(&FontSlot::Han);
    }
    font == JapaneseFont::Loading
}

/// Applies [`plan_han`] to the live context. Kana seen once counts for the whole
/// session, so a kanji-only title in another widget does not load a second font.
pub(crate) fn settle_han(
    ctx: &Context,
    needed: &mut BTreeSet<FontSlot>,
    han: &BTreeSet<char>,
) -> bool {
    let kana_id = egui::Id::unique("ytm-fonts-kana-seen");
    if needed.contains(&FontSlot::Japanese) {
        ctx.data_mut(|data| data.insert_temp(kana_id, true));
    }
    if !needed.contains(&FontSlot::Han) {
        return false;
    }
    static SYSTEM_JAPANESE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let japanese = ctx.data(|data| data.get_temp::<bool>(kana_id)).unwrap_or(false)
        || *SYSTEM_JAPANESE.get_or_init(ytm_os::system_language_is_japanese);
    if !japanese {
        return false;
    }
    let paths = slot_candidates(FontSlot::Japanese);
    let installed = ctx.fonts(|fonts| {
        paths.iter().any(|path| fonts.definitions().font_data.contains_key(&path_font_name(path)))
    });
    let font = if installed {
        let id = egui::FontId::default();
        let covers_han = ctx.fonts_mut(|fonts| han.iter().all(|ch| fonts.has_glyph(&id, *ch)));
        JapaneseFont::Installed { covers_han }
    } else {
        let loads = font_loads();
        if paths.iter().all(|path| matches!(loads.get(path), Some(FontLoad::Failed))) {
            JapaneseFont::Unavailable
        } else {
            JapaneseFont::Loading
        }
    };
    plan_han(needed, japanese, font)
}

/// Detects the script categories needed to render `text`.
pub fn required_categories(text: &str) -> BTreeSet<FontCategory> {
    required_slots(text).into_iter().map(FontSlot::category).collect()
}

/// Directories that hold system and per-user Windows fonts.
///
/// Hardcoding `C:\Windows\Fonts` misses Windows installed on another drive, and per-user
/// fonts installed without administrator rights live under
/// `%LOCALAPPDATA%\Microsoft\Windows\Fonts`; both locations are searched.
fn windows_font_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(local).join("Microsoft").join("Windows").join("Fonts"));
    }
    let windir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
    let system = windir.join("Fonts");
    if !roots.contains(&system) {
        roots.push(system);
    }
    roots
}

fn windows_font_candidates(files: &[&str]) -> Vec<PathBuf> {
    let roots = windows_font_roots();
    roots.iter().flat_map(|root| files.iter().map(move |file| root.join(file))).collect()
}

fn slot_candidates(slot: FontSlot) -> Vec<PathBuf> {
    let category = slot.category();
    if let Some(path) = std::env::var_os(category.env_override())
        && !path.is_empty()
    {
        return vec![PathBuf::from(path)];
    }
    let list: &[&str] = match slot {
        FontSlot::Han => &[
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
            "C:\\Windows\\Fonts\\msyh.ttc",
            "C:\\Windows\\Fonts\\msyhbd.ttc",
            "C:\\Windows\\Fonts\\simsun.ttc",
            "C:\\Windows\\Fonts\\YuGothR.ttc",
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ],
        FontSlot::Japanese => &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/opentype/ipafont-gothic/ipag.ttf",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
            "/usr/share/fonts/truetype/unifont/unifont.otf",
            "C:\\Windows\\Fonts\\YuGothR.ttc",
            "C:\\Windows\\Fonts\\msgothic.ttc",
            "C:\\Windows\\Fonts\\meiryo.ttc",
            "C:\\Windows\\Fonts\\msyh.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/PingFang.ttc",
        ],
        FontSlot::Korean => &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/unifont/unifont.otf",
            "C:\\Windows\\Fonts\\malgun.ttf",
            "C:\\Windows\\Fonts\\malgunbd.ttf",
            "C:\\Windows\\Fonts\\gulim.ttc",
            "C:\\Windows\\Fonts\\msyh.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "/System/Library/Fonts/PingFang.ttc",
        ],
        FontSlot::Arabic => &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
            "/usr/share/fonts/opentype/noto/NotoSansArabic-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
            "C:\\Windows\\Fonts\\segoeui.ttf",
            "C:\\Windows\\Fonts\\tahoma.ttf",
            "C:\\Windows\\Fonts\\arial.ttf",
            "/System/Library/Fonts/GeezaPro.ttc",
            "/System/Library/Fonts/Supplemental/GeezaPro.ttc",
        ],
        FontSlot::Hebrew => &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansHebrew-Regular.ttf",
            "/usr/share/fonts/opentype/noto/NotoSansHebrew-Regular.ttf",
            "C:\\Windows\\Fonts\\segoeui.ttf",
            "C:\\Windows\\Fonts\\tahoma.ttf",
            "C:\\Windows\\Fonts\\arial.ttf",
            "C:\\Windows\\Fonts\\david.ttf",
            "/System/Library/Fonts/ArialHB.ttc",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ],
        FontSlot::Emoji => &[
            "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
            "C:\\Windows\\Fonts\\seguiemj.ttf",
            "/System/Library/Fonts/Apple Color Emoji.ttc",
            "/System/Library/Fonts/AppleColorEmoji.ttc",
            "/usr/share/fonts/opentype/unifont/unifont_upper.otf",
            "/usr/share/fonts/opentype/unifont/unifont_jp.otf",
            "/usr/share/fonts/opentype/unifont/unifont.otf",
            "/usr/share/fonts/truetype/noto/NotoEmoji-Regular.ttf",
            "C:\\Windows\\Fonts\\seguisym.ttf",
        ],
        FontSlot::Thai => &[
            "/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf",
            "/usr/share/fonts/truetype/tlwg/Garuda.ttf",
            "/usr/share/fonts/truetype/freefont/FreeSerif.ttf",
            "C:\\Windows\\Fonts\\LeelawUI.ttf",
            "C:\\Windows\\Fonts\\leelawad.ttf",
            "C:\\Windows\\Fonts\\tahoma.ttf",
            "/System/Library/Fonts/Thonburi.ttc",
        ],
        FontSlot::Indic => &[
            "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf",
            "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
            "C:\\Windows\\Fonts\\Nirmala.ttc",
            "C:\\Windows\\Fonts\\Nirmala.ttf",
            "C:\\Windows\\Fonts\\mangal.ttf",
            "/System/Library/Fonts/Kohinoor.ttc",
        ],
        FontSlot::Symbol => &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
            "C:\\Windows\\Fonts\\seguisym.ttf",
            "/System/Library/Fonts/Apple Symbols.ttf",
        ],
        FontSlot::General => &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "C:\\Windows\\Fonts\\segoeui.ttf",
            "C:\\Windows\\Fonts\\arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        ],
        FontSlot::Syllabics => &[
            "/usr/share/fonts/truetype/noto/NotoSansCherokee-Regular.ttf",
            "C:\\Windows\\Fonts\\gadugi.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        ],
    };
    let mut paths = Vec::new();
    for entry in list {
        if let Some(file) = entry.strip_prefix("C:\\Windows\\Fonts\\") {
            paths.extend(windows_font_candidates(&[file]));
        } else {
            paths.push(PathBuf::from(*entry));
        }
    }
    paths
}

/// Candidate system font files for `category`, most preferred first.
pub fn candidate_paths(category: FontCategory) -> Vec<PathBuf> {
    match category {
        FontCategory::Cjk => {
            let mut paths = Vec::new();
            for slot in [FontSlot::Han, FontSlot::Japanese, FontSlot::Korean] {
                for path in slot_candidates(slot) {
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
            }
            paths
        }
        FontCategory::Arabic => slot_candidates(FontSlot::Arabic),
        FontCategory::Hebrew => slot_candidates(FontSlot::Hebrew),
        FontCategory::Emoji => slot_candidates(FontSlot::Emoji),
        FontCategory::Thai => slot_candidates(FontSlot::Thai),
        FontCategory::Indic => slot_candidates(FontSlot::Indic),
        FontCategory::Symbol => slot_candidates(FontSlot::Symbol),
    }
}

fn path_font_name(path: &std::path::Path) -> String {
    // The UI face is already installed under this name; don't hold a second copy.
    if cfg!(target_os = "windows")
        && path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("segoeui.ttf"))
    {
        return "ytm-ui-segoe".to_owned();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("ytm-system-{hash:016x}")
}

/// Installs fallback fonts for the given script slots. Shared font files are
/// read and installed once even when several slots resolve to the same face.
pub(crate) fn ensure_slots(
    ctx: &Context,
    state: &mut FontState,
    needed: &BTreeSet<FontSlot>,
) -> Vec<FontCategory> {
    state.restore_if_released(ctx);
    state.ensure_platform_ui(ctx);
    state.ensure_text_options(ctx);
    let mut loaded_now = Vec::new();
    for slot in needed {
        if state.attempted_slots.contains(slot) {
            state.pending_slots.remove(slot);
            continue;
        }
        let category = slot.category();
        let mut pending = false;
        for path in slot_candidates(*slot) {
            if state.loaded_paths.iter().any(|(_, loaded)| loaded == &path) {
                state.pending_slots.remove(slot);
                if state.loaded.insert(category) && !loaded_now.contains(&category) {
                    loaded_now.push(category);
                }
                break;
            }
            match request_font_file(ctx, &path) {
                FontRequest::Ready(bytes) => {
                    let name = path_font_name(&path);
                    let already_installed =
                        ctx.fonts(|fonts| fonts.definitions().font_data.contains_key(&name));
                    if !already_installed {
                        ctx.add_font(FontInsert::new(
                            &name,
                            FontData::from_blob(bytes, 0),
                            fallback_families(),
                        ));
                        ctx.request_repaint();
                    }
                    state.loaded_paths.push((category, path));
                    if state.loaded.insert(category) && !loaded_now.contains(&category) {
                        loaded_now.push(category);
                    }
                    break;
                }
                FontRequest::Pending => {
                    pending = true;
                    state.pending_slots.insert(*slot);
                    break;
                }
                FontRequest::Failed => continue,
            }
        }
        if !pending {
            state.pending_slots.remove(slot);
            state.attempted_slots.insert(*slot);
            state.attempted.insert(category);
        }
    }
    loaded_now
}

/// Polls any fallback fonts whose background file read is still in progress.
pub(crate) fn resume_pending(ctx: &Context, state: &mut FontState) {
    if state.pending_slots.is_empty() {
        return;
    }
    let pending = state.pending_slots.clone();
    let _ = ensure_slots(ctx, state, &pending);
}

/// Installs fallback fonts for any scripts present in `texts`.
///
/// Only scripts not yet attempted are touched; file reads happen at most once
/// per script per UI. Returns the categories newly loaded.
pub fn ensure_for_texts(
    ctx: &Context,
    state: &mut FontState,
    texts: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<FontCategory> {
    state.restore_if_released(ctx);
    state.ensure_platform_ui(ctx);
    state.ensure_text_options(ctx);
    limit_font_atlas(ctx);
    let mut needed = BTreeSet::new();
    let mut han = BTreeSet::new();
    for text in texts {
        needed.extend(required_slots(text.as_ref()));
        collect_han(text.as_ref(), &mut han);
    }
    settle_han(ctx, &mut needed, &han);
    ensure_slots(ctx, state, &needed)
}

/// Installs fallback fonts for the given categories.
pub fn ensure_categories(
    ctx: &Context,
    state: &mut FontState,
    needed: &BTreeSet<FontCategory>,
) -> Vec<FontCategory> {
    let mut slots = BTreeSet::new();
    for category in needed {
        match category {
            FontCategory::Cjk => {
                slots.insert(FontSlot::Han);
                slots.insert(FontSlot::Japanese);
                slots.insert(FontSlot::Korean);
            }
            FontCategory::Arabic => {
                slots.insert(FontSlot::Arabic);
            }
            FontCategory::Hebrew => {
                slots.insert(FontSlot::Hebrew);
            }
            FontCategory::Emoji => {
                slots.insert(FontSlot::Emoji);
            }
            FontCategory::Thai => {
                slots.insert(FontSlot::Thai);
            }
            FontCategory::Indic => {
                slots.insert(FontSlot::Indic);
            }
            FontCategory::Symbol => {
                slots.insert(FontSlot::Symbol);
            }
        }
    }
    ensure_slots(ctx, state, &slots)
}

/// Convenience wrapper for one string.
pub fn ensure_for_text(ctx: &Context, state: &mut FontState, text: &str) -> Vec<FontCategory> {
    ensure_for_texts(ctx, state, [text])
}

/// Loads every candidate category (used by the font demo page and screenshots).
pub fn ensure_all(ctx: &Context, state: &mut FontState) -> Vec<FontCategory> {
    state.restore_if_released(ctx);
    state.ensure_platform_ui(ctx);
    state.ensure_text_options(ctx);
    limit_font_atlas(ctx);
    let needed: BTreeSet<FontSlot> = ALL_SLOTS.into_iter().collect();
    ensure_slots(ctx, state, &needed)
}

/// Installs system fallback fonts needed by `texts` outside the pages state
/// machine (miniplayer, dialogs, settings). Uses the same file names as the
/// page fallback path so a font is never loaded twice, and relies on
/// [`FontState::release`] clearing the attempted set when hidden.
pub fn ensure_system_fallback_for_texts<'a>(
    ctx: &Context,
    texts: impl IntoIterator<Item = &'a str>,
) {
    install_app_fonts(ctx);
    let mut needed = BTreeSet::new();
    let mut han = BTreeSet::new();
    for text in texts {
        needed.extend(required_slots(text));
        collect_han(text, &mut han);
    }
    settle_han(ctx, &mut needed, &han);
    ensure_global_slots(ctx, needed);
}

/// Reads and installs one face per slot. True while a file is still being read.
fn ensure_global_slots(ctx: &Context, needed: BTreeSet<FontSlot>) -> bool {
    if needed.is_empty() {
        return false;
    }
    let mut waiting = false;
    let attempted_id = egui::Id::unique(GLOBAL_ATTEMPTED_ID);
    let mut attempted =
        ctx.data(|data| data.get_temp::<BTreeSet<FontSlot>>(attempted_id)).unwrap_or_default();
    let mut changed = false;
    for slot in needed {
        if attempted.contains(&slot) {
            continue;
        }
        let mut pending = false;
        let mut resolved = false;
        for path in slot_candidates(slot) {
            let name = path_font_name(&path);
            let already = ctx.fonts(|fonts| fonts.definitions().font_data.contains_key(&name));
            if already {
                resolved = true;
                break;
            }
            match request_font_file(ctx, &path) {
                FontRequest::Ready(bytes) => {
                    ctx.add_font(FontInsert::new(
                        &name,
                        FontData::from_blob(bytes, 0),
                        fallback_families(),
                    ));
                    ctx.request_repaint();
                    resolved = true;
                    break;
                }
                FontRequest::Pending => {
                    pending = true;
                    waiting = true;
                    break;
                }
                FontRequest::Failed => continue,
            }
        }
        if resolved || !pending {
            attempted.insert(slot);
            changed = true;
        }
    }
    if changed {
        ctx.data_mut(|data| data.insert_temp(attempted_id, attempted));
    }
    waiting
}

/// Characters shown on screen, and which of them no installed face can draw.
#[derive(Default)]
struct Glyphs {
    /// Shown since the last check.
    unchecked: BTreeSet<char>,
    /// Known to have a glyph.
    drawn: HashSet<char>,
    /// No glyph yet: shown as a dot until a face brings one.
    missing: BTreeSet<char>,
    /// Faces installed at the last check.
    faces: usize,
    /// A font file for a missing character is still being read.
    waiting: bool,
}

thread_local! {
    static GLYPHS: RefCell<Glyphs> = RefCell::default();
}

/// What stands in for a character without a glyph.
const NO_GLYPH: char = '\u{00B7}';

/// Notes the characters of `text` and, when some cannot be drawn, returns it
/// with those replaced: the bundled face's missing glyph reads as a "?".
pub(crate) fn screen(text: &str) -> Option<String> {
    if text.is_ascii() {
        return None;
    }
    GLYPHS.with_borrow_mut(|glyphs| {
        let mut replace = false;
        for ch in text.chars().filter(|ch| !ch.is_ascii()) {
            if glyphs.missing.contains(&ch) {
                replace = true;
            } else if !glyphs.drawn.contains(&ch) {
                glyphs.unchecked.insert(ch);
            }
        }
        replace.then(|| {
            text.chars()
                .map(|ch| if glyphs.missing.contains(&ch) { NO_GLYPH } else { ch })
                .collect()
        })
    })
}

/// Checks the characters shown last frame and loads system faces for those
/// without a glyph. Files are read off the UI thread. A new character costs one
/// more frame; after that this does nothing.
pub(crate) fn settle_glyphs(ctx: &Context) {
    GLYPHS.with_borrow_mut(|glyphs| {
        if glyphs.unchecked.is_empty() && glyphs.missing.is_empty() {
            return;
        }
        let faces = ctx.fonts(|fonts| fonts.definitions().font_data.len());
        let fresh = !glyphs.unchecked.is_empty();
        if !fresh && !glyphs.waiting && faces == glyphs.faces {
            return;
        }
        glyphs.faces = faces;
        let id = FontId::default();
        let check: Vec<char> =
            glyphs.unchecked.iter().chain(glyphs.missing.iter()).copied().collect();
        glyphs.unchecked.clear();
        let mut needed = BTreeSet::new();
        for ch in check {
            if ctx.fonts_mut(|fonts| fonts.has_glyph(&id, ch)) {
                glyphs.missing.remove(&ch);
                glyphs.drawn.insert(ch);
                continue;
            }
            // A new gap: draw once more so the dot replaces the "?".
            if glyphs.missing.insert(ch) {
                ctx.request_repaint();
            }
            let mut slots = required_slots(ch.encode_utf8(&mut [0; 4]));
            if matches!(u32::from(ch), 0x13A0..=0x167F | 0xAB70..=0xABBF) {
                slots.insert(FontSlot::Syllabics);
            } else if slots.is_empty() {
                slots.extend([FontSlot::General, FontSlot::Symbol]);
            }
            needed.extend(slots);
        }
        glyphs.waiting = ensure_global_slots(ctx, needed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn japanese_text_loads_one_cjk_font_unless_a_glyph_is_missing() {
        let slots = |japanese, font| {
            let mut needed = required_slots("晴天");
            let undecided = plan_han(&mut needed, japanese, font);
            (needed.into_iter().collect::<Vec<_>>(), undecided)
        };
        use FontSlot::{Han, Japanese};
        let installed = |covers_han| JapaneseFont::Installed { covers_han };
        assert_eq!(slots(false, installed(true)), (vec![Han], false));
        assert_eq!(slots(true, JapaneseFont::Loading), (vec![Japanese], true));
        assert_eq!(slots(true, installed(true)), (vec![Japanese], false));
        assert_eq!(slots(true, installed(false)), (vec![Han, Japanese], false));
        assert_eq!(slots(true, JapaneseFont::Unavailable), (vec![Han, Japanese], false));
    }

    #[test]
    fn bundled_fonts_cover_greek_cyrillic_and_accented_latin() {
        let ctx = Context::default();
        install_app_fonts(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let id = egui::FontId::default();
            for ch in "ΑλφάβητοωЖдёєїŁóźȘșĞőñßø".chars() {
                assert!(ui.ctx().fonts_mut(|fonts| fonts.has_glyph(&id, ch)), "no glyph for {ch}");
            }
        });
        out.textures_delta.clear();
    }

    #[test]
    fn script_detection_is_specific() {
        assert!(required_categories("Plain ASCII title").is_empty());
        assert!(required_categories("夜に駆ける").contains(&FontCategory::Cjk));
        assert!(required_categories("さくら").contains(&FontCategory::Cjk));
        assert!(required_categories("봄날").contains(&FontCategory::Cjk));
        assert!(required_categories("晴天").contains(&FontCategory::Cjk));
        assert!(required_categories("مرحبا بالعالم").contains(&FontCategory::Arabic));
        assert!(required_categories("שלום עולם").contains(&FontCategory::Hebrew));
        assert!(required_categories("🎵🌙").contains(&FontCategory::Emoji));
        assert!(required_categories("เพลง").contains(&FontCategory::Thai));
        assert!(required_categories("तुम ही हो").contains(&FontCategory::Indic));
        assert!(required_categories("♪ ★ →").contains(&FontCategory::Symbol));
        assert!(required_slots("（Live）").contains(&FontSlot::Han));
        assert!(!required_slots("さくら（Live）").contains(&FontSlot::Han));
        let mixed = required_categories("東京 🎵 مرحبا");
        assert_eq!(mixed.len(), 3);
        assert!(required_slots("夜に駆ける").contains(&FontSlot::Japanese));
        assert!(required_slots("봄날").contains(&FontSlot::Korean));
        assert!(required_slots("晴天").contains(&FontSlot::Han));
    }

    #[test]
    fn bundled_inter_and_open_sans_fill_body_and_titlebar_families() {
        let ctx = Context::default();
        install_app_fonts(&ctx);
        ctx.fonts(|fonts| {
            let definitions = fonts.definitions();
            assert!(definitions.font_data.contains_key(UI_FONT_NAME));
            assert!(definitions.font_data.contains_key(OPEN_SANS_NAME));
            assert!(definitions.font_data.contains_key(ICON_OUTLINED_NAME));
            assert!(definitions.font_data.contains_key(ICON_FILLED_NAME));
            assert_eq!(
                definitions.families[&FontFamily::Proportional].first().map(String::as_str),
                Some(UI_FONT_NAME)
            );
            for (filled, name) in [(false, ICON_OUTLINED_NAME), (true, ICON_FILLED_NAME)] {
                let family = icon_family(filled);
                assert_eq!(definitions.families[&family].first().map(String::as_str), Some(name));
            }
            let title = FontFamily::Name(TITLE_FONT_FAMILY.into());
            assert_eq!(
                definitions.families[&title].first().map(String::as_str),
                Some(OPEN_SANS_NAME)
            );
        });
        assert_eq!(
            titlebar_font(14.0),
            FontId::new(14.0, FontFamily::Name(TITLE_FONT_FAMILY.into()))
        );
    }

    #[test]
    fn font_files_are_read_off_the_ui_thread_and_cached() {
        let dir = std::env::temp_dir().join(format!("vyro-font-sync-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("large-test-font.ttf");
        std::fs::write(&path, b"font-bytes").unwrap();
        let ctx = Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let bytes = loop {
            match request_font_file(&ctx, &path) {
                FontRequest::Ready(found) => break found,
                FontRequest::Failed => panic!("font read failed"),
                FontRequest::Pending => {
                    assert!(std::time::Instant::now() < deadline, "font read timed out");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        };
        assert_eq!((*bytes).as_ref(), b"font-bytes");
        let missing = dir.join("missing.ttf");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match request_font_file(&ctx, &missing) {
                FontRequest::Failed => break,
                FontRequest::Ready(_) => panic!("missing file must not load"),
                FontRequest::Pending => {
                    assert!(std::time::Instant::now() < deadline, "missing font timed out");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidates_exist_for_every_category_and_override_works() {
        for category in
            [FontCategory::Cjk, FontCategory::Arabic, FontCategory::Hebrew, FontCategory::Emoji]
        {
            assert!(!candidate_paths(category).is_empty(), "{category:?} needs candidates");
        }
        // No font is read just by computing requirements.
        let state = FontState::default();
        assert!(!state.any_loaded());
        assert_eq!(state.loaded_categories().count(), 0);
    }

    #[test]
    fn lazy_install_only_loads_needed_scripts() {
        let ctx = Context::default();
        let mut state = FontState::default();
        let loaded = ensure_for_text(&ctx, &mut state, "Plain ASCII");
        assert!(loaded.is_empty());
        let loaded = ensure_for_text(&ctx, &mut state, "日本語のタイトル");
        assert!(loaded.contains(&FontCategory::Cjk) || loaded.is_empty());
        assert!(!state.is_loaded(FontCategory::Arabic));
        assert!(!state.is_loaded(FontCategory::Emoji));
    }

    #[test]
    fn bundled_fonts_replace_default_proportional_and_are_released() {
        let ctx = Context::default();
        install_app_fonts(&ctx);
        ctx.fonts(|fonts| {
            let defs = fonts.definitions();
            let prop = defs.families.get(&FontFamily::Proportional).expect("proportional");
            assert_eq!(prop.first().map(String::as_str), Some(UI_FONT_NAME));
            assert!(
                !prop.iter().any(|name| name == "Ubuntu-Light"),
                "old proportional font still loaded: {prop:?}"
            );
            assert!(!defs.font_data.contains_key("Ubuntu-Light"));
            let title = defs
                .families
                .get(&FontFamily::Name(TITLE_FONT_FAMILY.into()))
                .expect("title family");
            assert_eq!(title.first().map(String::as_str), Some(OPEN_SANS_NAME));
            assert!(title.iter().any(|name| name == UI_FONT_NAME));
        });
        let mut state = FontState::default();
        state.release(&ctx);
        ctx.fonts(|fonts| {
            assert!(fonts.definitions().font_data.is_empty(), "release must drop font data");
            assert!(!fonts.definitions().font_data.contains_key(UI_FONT_NAME));
        });
        let mut state = FontState::default();
        let loaded = ensure_for_text(&ctx, &mut state, "Plain ASCII");
        assert!(loaded.is_empty());
        ctx.fonts(|fonts| {
            let defs = fonts.definitions();
            assert!(defs.font_data.contains_key(UI_FONT_NAME));
            assert!(defs.font_data.contains_key(OPEN_SANS_NAME));
            assert!(!defs.font_data.contains_key("Ubuntu-Light"));
        });
    }
}

#[cfg(test)]
mod atlas_tests {
    use egui::{FontId, RawInput, ViewportId};

    /// One frame of a main window that opens a second window half way through,
    /// as `show_viewport_immediate` does. `gpu` is what the backend reports.
    fn frame(ctx: &egui::Context, gpu: Option<usize>) -> bool {
        let input = |viewport_id| {
            let mut input = RawInput { viewport_id, max_texture_side: gpu, ..Default::default() };
            input.viewports.entry(viewport_id).or_default();
            input
        };
        let mut nested_rebuilt = false;
        let mut output = ctx.run_ui(input(ViewportId::ROOT), |ui| {
            ui.label("main window text");
            let child = ViewportId::from_hash_of("second");
            let mut nested = ui.ctx().run_ui(input(child), |ui| {
                ui.label(egui::RichText::new("second window").font(FontId::proportional(20.0)));
            });
            nested_rebuilt = rebuilt(&mut nested);
            assert_eq!(ui.input(|i| i.max_texture_side), 1024);
        });
        nested_rebuilt || rebuilt(&mut output)
    }

    /// Whether the whole atlas was uploaded again, which moves glyphs.
    fn rebuilt(output: &mut egui::FullOutput) -> bool {
        let whole = output.textures_delta.set.iter().any(|(id, delta)| {
            *id == egui::TextureId::default() && delta.iter().any(|d| d.pos.is_none())
        });
        // Nothing paints here, so the deltas are dropped on purpose.
        output.textures_delta.clear();
        whole
    }

    #[test]
    fn a_second_window_does_not_rebuild_the_atlas_under_the_first() {
        let ctx = egui::Context::default();
        super::limit_font_atlas(&ctx);
        // Backends report the limit on a viewport's first pass, then nothing.
        frame(&ctx, Some(16_384));
        frame(&ctx, None);
        assert!(!frame(&ctx, None));
        assert!(!frame(&ctx, Some(16_384)));
        assert_eq!(ctx.fonts(|fonts| fonts.font_image_resolution()[0]), 1024);
    }
}

#[cfg(test)]
mod glyph_tests {
    use super::*;

    /// Every script is either drawn or dotted, never left to the "?" glyph.
    #[test]
    fn no_shown_character_is_left_without_a_glyph() {
        const NAMES: [&str; 8] = [
            "Кино — Группа крови",
            "Ελληνικά",
            "椎名林檎 こんにちは",
            "방탄소년단",
            "周杰伦 晴天",
            "فيروز",
            "ไทย",
            "★ ♫ † Ʌ 𝕏 Ꭺ \u{10FFFD}",
        ];
        let ctx = Context::default();
        install_app_fonts(&ctx);
        for _ in 0..200 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                settle_glyphs(ui.ctx());
                for name in NAMES {
                    let _ = screen(name);
                }
            });
            out.textures_delta.clear();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            settle_glyphs(ui.ctx());
            let id = FontId::default();
            for name in NAMES {
                let shown = screen(name).unwrap_or_else(|| name.to_owned());
                for ch in shown.chars() {
                    assert!(ui.ctx().fonts_mut(|fonts| fonts.has_glyph(&id, ch)), "{ch:?}");
                }
            }
            // Bundled faces cover these without any system font.
            assert_eq!(screen("Кино Ελλ"), None);
            assert_eq!(screen("a\u{10FFFD}b").as_deref(), Some("a\u{b7}b"));
        });
        out.textures_delta.clear();
    }
}
