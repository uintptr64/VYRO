//! The Settings window: every original section and label with native controls.

use crate::widgets::controls::HoverTip as _;
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role,
};

use super::components::{self, ButtonKind, Icon};
use super::model::UiPlatform;
use super::model::*;
use super::settings_audio::audio_quality_section;
use super::settings_discover::recommendations_section;
use crate::theme::ThemeTokens;

/// The name and short version the user sees ("VYRO 0.7").
const PRODUCT_TITLE: &str =
    concat!("VYRO ", env!("CARGO_PKG_VERSION_MAJOR"), ".", env!("CARGO_PKG_VERSION_MINOR"));

/// Sidebar tabs in the original settings window, in order (About pushed to the bottom).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    /// General.
    #[default]
    General,
    /// Playback.
    Playback,
    /// Integrations.
    Integrations,
    /// Shortcuts.
    Shortcuts,
    /// About.
    About,
}

impl SettingsTab {
    /// All tabs in sidebar order.
    pub const ALL: [SettingsTab; 5] = [
        SettingsTab::General,
        SettingsTab::Playback,
        SettingsTab::Integrations,
        SettingsTab::Shortcuts,
        SettingsTab::About,
    ];

    /// Verbatim sidebar label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Playback => "Playback",
            Self::Integrations => "Integrations",
            Self::Shortcuts => "Shortcuts",
            Self::About => "About",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::General => Icon::Settings,
            Self::Playback => Icon::MusicNote,
            Self::Integrations => Icon::Wifi,
            Self::Shortcuts => Icon::Keyboard,
            Self::About => Icon::Info,
        }
    }

    /// Parses a tab name from a search, deep link or saved value; anything unknown
    /// (including the removed Appearance tab) falls back to General.
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "playback" => Self::Playback,
            "integrations" => Self::Integrations,
            "shortcuts" => Self::Shortcuts,
            "about" => Self::About,
            _ => Self::General,
        }
    }
}

/// Esoteric ephemeral UI state owned by the settings window.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingsState {
    /// Selected sidebar tab.
    pub active_tab: SettingsTab,
    /// Red "Restart VYRO to use this" banner shown after touching a restart setting.
    pub restart_banner: bool,
    /// Which shortcut recorder currently captures keyboard input.
    pub editing_shortcut: Option<ShortcutSlot>,
    /// Recorder feedback (conflict / unsupported key).
    pub recorder_message: Option<ShortcutRecorderMessage>,
    /// Test/screenshot-only scroll position override; `None` keeps normal scrolling.
    pub scroll_override: Option<f32>,
}

/// Visual weight of a shortcut recorder message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutRecorderMessageKind {
    /// The accelerator is already used by another slot.
    Conflict,
    /// The pressed key cannot be bound.
    Unsupported,
}

/// One line of feedback below the shortcuts recorder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutRecorderMessage {
    /// Category.
    pub kind: ShortcutRecorderMessageKind,
    /// Human-readable message.
    pub text: String,
}

/// Actions emitted by the settings window.
///
/// The app translates these into `SettingsStore` writes, memory-store flags,
/// integration toggles and updater calls; the window itself never calls a service.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    /// Close the settings window.
    Close,
    /// Restart the app (restart banner button).
    RestartApp,
    /// Write a boolean setting keyed by its exact `config.json` key.
    SetBool {
        /// Dotted `config.json` key.
        key: &'static str,
        /// New value.
        value: bool,
    },
    /// Write an integer setting keyed by its exact `config.json` key.
    SetInteger {
        /// Dotted `config.json` key.
        key: &'static str,
        /// New value.
        value: i64,
    },
    /// Write a string setting keyed by its exact `config.json` key.
    SetString {
        /// Dotted `config.json` key.
        key: &'static str,
        /// New value.
        value: String,
    },
    /// Write a fractional-number setting keyed by its exact `config.json` key.
    SetNumber {
        /// Dotted `config.json` key.
        key: &'static str,
        /// New value.
        value: f64,
    },
    /// Write an optional-string setting keyed by its exact `config.json` key.
    SetNullableString {
        /// Dotted `config.json` key.
        key: &'static str,
        /// New value (`None` for JSON null).
        value: Option<String>,
    },
    /// Set the companion authorization-window armed flag (memory store).
    SetCompanionAuthWindowEnabled(bool),
    /// Revoke one authorized companion by app id.
    RevokeCompanion {
        /// Application id to remove from the token list.
        app_id: String,
    },
    /// Forget everything the recommendations learned (already confirmed).
    ResetRecommendations,
    /// Retry starting the companion server after a failure.
    RetryCompanionServer,
    /// Turn Discord presence off and on again (Retry button).
    RetryDiscord,
    /// Create the per-user Start-menu shortcut carrying the app identity.
    InstallStartMenuShortcut,
    /// Remove the per-user Start-menu shortcut.
    RemoveStartMenuShortcut,
    /// Check for updates manually (About tab).
    CheckForUpdates,
    /// Restart into the staged update (About tab).
    RestartToUpdate,
    /// Try a version that failed to install once more (About tab).
    RetryUpdate,
    /// Copy version and memory/renderer diagnostics to the clipboard (About tab).
    CopyBuildInfo,
    /// Open the "What's new" window (About tab).
    ShowWhatsNew,
    /// Open an external URL (About links).
    OpenUrl(String),
    /// Clear the persistent native STOP marker after review.
    ResetNativeEngineStop,
    /// Restart the current song with the current audio quality settings.
    ApplyAudioQualityNow,
}

impl SettingsAction {
    fn set_bool(key: &'static str, value: bool) -> Self {
        Self::SetBool { key, value }
    }
}

/// Where the shell publishes the area its toasts cover, while there are any.
pub const TOAST_STACK_ID: &str = "ytm-toast-stack";

/// What "Bring back my last song" does; quoted in the user guide.
pub const CONTINUE_DESCRIPTION: &str =
    "When you open the app, your last track comes back where you stopped.";

/// Renders the complete Settings window (36 px title bar + sidebar + content) into `ui`.
///
/// The caller provides a full-window `Ui` (for example a `CentralPanel` with no margin).
pub fn show_settings(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut SettingsState,
    view: &SettingsView,
) -> Vec<SettingsAction> {
    components::install_system_fallback_fonts(ui.ctx());
    components::fill_background(ui, tokens);
    let mut actions = Vec::new();
    let width = ui.available_width();
    let (title_rect, _) =
        ui.allocate_exact_size(Vec2::new(width, components::TITLE_BAR_HEIGHT), Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new().max_rect(title_rect).layout(Layout::left_to_right(Align::Center)),
    );
    if components::window_title_bar(
        &mut child,
        tokens,
        components::TitleBarOptions {
            title: "Settings",
            icon: Some(Icon::Settings),
            show_close: true,
            drag: false,
        },
    ) == components::TitleBarEvent::Close
    {
        actions.push(SettingsAction::Close);
    }
    let body =
        Rect::from_min_max(Pos2::new(ui.max_rect().left(), title_rect.bottom()), ui.max_rect().max);
    let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body));
    let sidebar_width = (ui.max_rect().width() * 0.25).clamp(132.0, 220.0);
    let sidebar_rect =
        Rect::from_min_max(body.min, Pos2::new(body.left() + sidebar_width, body.bottom()));
    let content_rect = Rect::from_min_max(Pos2::new(sidebar_rect.right(), body.top()), body.max);
    // Sidebar
    let mut side = body_ui.new_child(
        egui::UiBuilder::new()
            .max_rect(sidebar_rect.shrink2(Vec2::new(0.0, 8.0)))
            .layout(Layout::top_down(Align::LEFT)),
    );
    side.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
    let tab_count = SettingsTab::ALL.len() - 1;
    let about_at_bottom = sidebar_rect.height() > 420.0;
    for tab in SettingsTab::ALL[..tab_count].iter().copied() {
        let selected = state.active_tab == tab;
        let response = tab_row(&mut side, tokens, tab, selected);
        crate::probe_record!(
            side.ctx(),
            "main",
            &format!("settings.tab.{}", tab.label()),
            response.rect,
            response.has_focus()
        );
        if response.clicked() {
            state.active_tab = tab;
        }
    }
    if about_at_bottom {
        let used = side.min_rect().height();
        let available = side.max_rect().height() - used;
        if available > 40.0 {
            side.add_space(available - 40.0);
        }
    }
    let about_response =
        tab_row(&mut side, tokens, SettingsTab::About, state.active_tab == SettingsTab::About);
    crate::probe_record!(
        side.ctx(),
        "main",
        &format!("settings.tab.{}", SettingsTab::About.label()),
        about_response.rect,
        about_response.has_focus()
    );
    if about_response.clicked() {
        state.active_tab = SettingsTab::About;
    }
    // Sidebar right border
    ui.painter().line_segment(
        [
            Pos2::new(sidebar_rect.right() - 0.5, body.top()),
            Pos2::new(sidebar_rect.right() - 0.5, body.bottom()),
        ],
        Stroke::new(1.0, tokens.border.to_color32()),
    );

    // Content, under the same quiet light as the main window.
    crate::widgets::paint::glow(
        ui.painter(),
        Pos2::new(content_rect.center().x, content_rect.top()),
        Vec2::new(content_rect.width() * 0.5, 200.0),
        tokens.glow.to_color32(),
    );
    let mut content = body_ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content_rect.shrink2(Vec2::new(16.0, 12.0)))
            .layout(Layout::top_down(Align::LEFT)),
    );
    let editing_shortcut_before = state.editing_shortcut.is_some();
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(("settings-scroll", state.active_tab.label()))
        .auto_shrink([false, false]);
    if let Some(y) = state.scroll_override {
        scroll = scroll.vertical_scroll_offset(y);
    }
    scroll.show(&mut content, |ui| {
        ui.add_space(4.0);
        // A readable column in the middle of wide windows: heading, then one card.
        let column = ui.available_width().min(CONTENT_MAX_WIDTH);
        let side = ((ui.available_width() - column) * 0.5).floor();
        ui.horizontal(|ui| {
            ui.add_space(side.max(0.0));
            ui.vertical(|ui| {
                ui.set_width(column);
                if state.restart_banner {
                    restart_banner(ui, tokens, &mut actions);
                    ui.add_space(8.0);
                }
                let tab = state.active_tab;
                if tab == SettingsTab::About {
                    about_tab(ui, tokens, view, &mut actions);
                    return;
                }
                ui.label(
                    RichText::new(tab.label())
                        .size(22.0)
                        .family(crate::widgets::fonts::face(
                            ui.ctx(),
                            crate::widgets::fonts::Weight::Bold,
                        ))
                        .color(tokens.text.to_color32()),
                );
                ui.add_space(4.0);
                if tab == SettingsTab::Playback {
                    audio_quality_section(ui, tokens, &view.audio, &mut actions);
                    recommendations_section(ui, tokens, view, &mut actions);
                }
                components::group(ui, tokens, None, |ui| match tab {
                    SettingsTab::General => general_tab(ui, tokens, view, &mut actions),
                    SettingsTab::Playback => {
                        playback_tab(ui, tokens, state, view, &mut actions);
                    }
                    SettingsTab::Integrations => {
                        integrations_tab(ui, tokens, view, &mut actions);
                    }
                    SettingsTab::Shortcuts => {
                        shortcuts_tab(ui, tokens, state, view, &mut actions);
                    }
                    SettingsTab::About => {}
                });
            });
        });
        ui.add_space(12.0);
    });

    if !editing_shortcut_before
        && state.editing_shortcut.is_none()
        && ui.input(|i| i.key_pressed(egui::Key::Escape))
    {
        actions.push(SettingsAction::Close);
    }
    actions
}

/// Widest the settings column gets, in points.
const CONTENT_MAX_WIDTH: f32 = 680.0;

fn tab_row(ui: &mut Ui, tokens: &ThemeTokens, tab: SettingsTab, selected: bool) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, tab.label()));
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let visual = rect.shrink2(Vec2::new(8.0, 2.0));
    let hover = crate::widgets::paint::transition(ui, response.id.with("hover"), hovered);
    if !selected {
        let radius = f32::from(crate::theme::RADIUS_CONTROL);
        crate::widgets::paint::hover_fill(ui.painter(), visual, radius, tokens, hover);
    }
    if selected {
        use crate::widgets::paint;
        if tokens.high_contrast {
            paint::gradient_rect(ui.painter(), visual, 8.0, paint::selected_stops(tokens));
        }
        let bar = Rect::from_min_max(
            Pos2::new(visual.left() + 2.0, visual.top() + 8.0),
            Pos2::new(visual.left() + 5.0, visual.bottom() - 8.0),
        );
        paint::gradient_rect(ui.painter(), bar, 1.5, paint::accent_stops(tokens));
    }
    let ink = if selected {
        tokens.text.to_color32()
    } else {
        components::ensure_contrast(
            tokens.text_muted.to_color32(),
            tokens.background.to_color32(),
            tokens,
        )
    };
    let icon_rect = Rect::from_center_size(
        Pos2::new(visual.left() + 20.0, visual.center().y),
        Vec2::splat(19.0),
    );
    components::draw_icon(ui.painter(), icon_rect, tab.icon(), ink);
    ui.painter().text(
        Pos2::new(visual.left() + 40.0, visual.center().y),
        egui::Align2::LEFT_CENTER,
        tab.label(),
        FontId::proportional(15.0),
        ink,
    );
    if response.has_focus() {
        let stroke = crate::widgets::style::focus_stroke(tokens);
        ui.painter().rect_stroke(
            visual.shrink(stroke.width * 0.5),
            CornerRadius::same(crate::theme::RADIUS_CONTROL),
            stroke,
            StrokeKind::Inside,
        );
    }
    response
}

fn restart_banner(ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<SettingsAction>) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::hover());
    let stops = crate::widgets::paint::fill_stops(tokens);
    crate::widgets::paint::gradient_rect(ui.painter(), rect, 12.0, stops);
    let ink = tokens.on_accent().to_color32();
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(Vec2::new(10.0, 6.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    let icon_rect = Rect::from_center_size(
        Pos2::new(child.cursor().min.x + 9.0, child.cursor().min.y + 14.0),
        Vec2::splat(16.0),
    );
    components::draw_icon(child.painter(), icon_rect, Icon::Update, ink);
    child.add_space(22.0);
    child.label(RichText::new("Restart VYRO to use this").size(15.0).color(ink));
    child.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let response = components::button(ui, tokens, "Restart", ButtonKind::Secondary, true);
        // Keep the banner button legible on the accent fill.
        if response.clicked() {
            actions.push(SettingsAction::RestartApp);
        }
    });
}

pub(crate) struct RowOptions<'a> {
    label: &'a str,
    description: Option<&'a str>,
    indent: bool,
    restart_required: bool,
    beta: bool,
    disabled_message: Option<&'a str>,
    disabled: bool,
    stacked: bool,
}

impl<'a> RowOptions<'a> {
    pub(crate) fn new(label: &'a str) -> Self {
        Self {
            label,
            description: None,
            indent: false,
            restart_required: false,
            beta: false,
            disabled_message: None,
            disabled: false,
            stacked: false,
        }
    }
    pub(crate) fn description(mut self, text: &'a str) -> Self {
        self.description = Some(text);
        self
    }
    fn indent(mut self) -> Self {
        self.indent = true;
        self
    }
    fn restart(mut self) -> Self {
        self.restart_required = true;
        self
    }
    fn beta(mut self) -> Self {
        self.beta = true;
        self
    }
    /// Put the control below the label and description instead of beside it.
    fn stacked(mut self) -> Self {
        self.stacked = true;
        self
    }
    pub(crate) fn disabled(mut self, message: &'a str) -> Self {
        self.disabled = true;
        self.disabled_message = Some(message);
        self
    }
}

fn approx_text_width(text: &str, size: f32) -> f32 {
    text.chars().map(|c| if c.is_ascii() { size * 0.56 } else { size * 1.02 }).sum()
}

fn approx_line_count(text: &str, width: f32, size: f32) -> usize {
    let mut lines = 1usize;
    let mut used = 0.0f32;
    for word in text.split_whitespace() {
        let word_w = approx_text_width(word, size);
        if used > 0.0 && used + word_w > width {
            lines += 1;
            used = 0.0;
        }
        if word_w > width {
            let extra = ((word_w / width).ceil() as usize).saturating_sub(1);
            lines += extra;
            used = word_w % width;
        } else {
            used += word_w + size * 0.35;
        }
    }
    lines
}

fn setting_text_block(ui: &mut Ui, tokens: &ThemeTokens, options: &RowOptions<'_>) {
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if options.disabled {
            components::badge(ui, tokens, "Unavailable", tokens.text_muted.to_color32());
        }
        ui.label(RichText::new(options.label).size(15.0).color(if options.disabled {
            components::muted_on(tokens, tokens.background.to_color32())
        } else {
            tokens.text.to_color32()
        }));
        if options.restart_required {
            components::badge(ui, tokens, "Restart required", tokens.warning.to_color32());
        }
        if options.beta {
            components::badge(ui, tokens, "Beta", tokens.accent.to_color32());
        }
    });
    let description = options.disabled_message.or(options.description);
    if let Some(description) = description {
        ui.add(
            egui::Label::new(
                RichText::new(description)
                    .size(13.0)
                    .color(components::muted_on(tokens, tokens.background.to_color32())),
            )
            .wrap(),
        );
    }
}

pub(crate) fn setting_row(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    options: RowOptions<'_>,
    control_width: f32,
    add_control: impl FnOnce(&mut Ui),
) -> egui::Response {
    let total = ui.available_width();
    let indent_pad = if options.indent { 24.0 } else { 0.0 };
    let label_width = if options.stacked {
        (total - indent_pad - 2.0).max(120.0)
    } else {
        (total - control_width - indent_pad - 18.0).max(120.0)
    };
    let mut badges_width = 0.0;
    if options.disabled {
        badges_width += approx_text_width("Unavailable", 10.0) + 22.0;
    }
    if options.restart_required {
        badges_width += approx_text_width("Restart required", 10.0) + 22.0;
    }
    if options.beta {
        badges_width += approx_text_width("Beta", 10.0) + 22.0;
    }
    let label_lines =
        approx_line_count(options.label, (label_width - badges_width).max(60.0), 14.0);
    let label_height = 20.0 * label_lines as f32;
    let description = options.disabled_message.or(options.description);
    let desc_height =
        description.map(|d| approx_line_count(d, label_width, 13.0) as f32 * 15.0).unwrap_or(0.0);
    let block_height = label_height + if desc_height > 0.0 { 2.0 + desc_height } else { 0.0 };
    let row_height = block_height.max(34.0);
    let inner = if options.stacked {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if options.indent {
                ui.add_space(14.0);
            }
            ui.vertical(|ui| {
                ui.set_width(label_width);
                setting_text_block(ui, tokens, &options);
                ui.add_space(4.0);
                add_control(ui);
            });
        })
    } else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if options.indent {
                ui.add_space(14.0);
            }
            ui.allocate_ui_with_layout(
                Vec2::new(label_width, row_height),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(label_width, block_height),
                        Layout::top_down(Align::LEFT),
                        |ui| setting_text_block(ui, tokens, &options),
                    );
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(control_width, row_height),
                    Layout::left_to_right(Align::Center),
                    |ui| add_control(ui),
                );
            });
        })
    };
    if options.indent {
        let rect = inner.response.rect;
        ui.painter().line_segment(
            [
                Pos2::new(rect.left() + 2.0, rect.top() + 4.0),
                Pos2::new(rect.left() + 2.0, rect.bottom() - 4.0),
            ],
            Stroke::new(1.0, tokens.border.to_color32()),
        );
    }
    ui.add_space(7.0);
    inner.response
}
fn general_tab(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    let row_w = 52.0;
    if view.platform.shows_hide_to_tray() {
        let mut value = view.hide_to_tray_on_close;
        let reason = view.hide_to_tray_on_close_disabled_reason.as_deref();
        let opts = match reason {
            Some(reason) => {
                RowOptions::new("Keep playing in the tray when closed").disabled(reason)
            }
            None => RowOptions::new("Keep playing in the tray when closed"),
        };
        setting_row(ui, tokens, opts, row_w, |ui| {
            if components::toggle(
                ui,
                tokens,
                &mut value,
                reason.is_none(),
                "Keep playing in the tray when closed",
            ) {
                actions.push(SettingsAction::set_bool(KEY_HIDE_TO_TRAY, value));
            }
        });
    }
    if view.platform == UiPlatform::Windows {
        let options = RowOptions::new("Graphics mode")
            .stacked()
            .description("Takes effect after a restart; try Classic if the window looks wrong.");
        setting_row(ui, tokens, options, 52.0, |ui| {
            super::settings_audio::pills(
                ui,
                tokens,
                "general.graphics",
                &view.graphics,
                [
                    ("automatic", "Automatic"),
                    ("composition", "Composition"),
                    ("classic", "Classic"),
                    ("compatibility", "OpenGL"),
                ]
                .into_iter(),
                actions,
            );
        });
    }
    {
        let mut value = view.start_on_boot;
        setting_row(ui, tokens, RowOptions::new("Open VYRO at sign-in"), row_w, |ui| {
            if components::toggle(ui, tokens, &mut value, true, "Open VYRO at sign-in") {
                actions.push(SettingsAction::set_bool(KEY_START_ON_BOOT, value));
            }
        });
    }
    let options = RowOptions::new("Notifications").stacked().description(
        "Important only: problems and Undo. Off: only tells you if your sign-in expires.",
    );
    setting_row(ui, tokens, options, 52.0, |ui| {
        super::settings_audio::pills(
            ui,
            tokens,
            KEY_NOTIFICATIONS,
            &view.notifications,
            [("all", "All"), ("important", "Important only"), ("off", "Off")].into_iter(),
            actions,
        );
    });
    if view.platform.shows_tray_style() {
        setting_row(ui, tokens, RowOptions::new("Tray icon colour"), 216.0, |ui| {
            let options = [("Auto", 0), ("White", 1), ("Black", 2)];
            if let Some(value) = components::select_i64(
                ui,
                tokens,
                "tray-icon-style",
                view.tray_icon_style,
                &options,
                "Tray icon colour",
                216.0,
                true,
            ) {
                actions.push(SettingsAction::SetInteger { key: KEY_TRAY_ICON_STYLE, value });
            }
        });
    }
}

fn playback_tab(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    _state: &mut SettingsState,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    if view.native_stop_active {
        egui::Frame::new()
            .fill(tokens.surface.to_color32())
            .corner_radius(CornerRadius::same(6))
            .stroke(crate::widgets::paint::edge(tokens))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let detail = view
                    .native_stop_reason
                    .as_deref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default();
                let notice = ui.label(format!(
                    "Playback stopped after a YouTube block or account warning{detail}. Review it, then reset it to try again."
                ));
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "settings.native_stop_notice",
                    notice.rect,
                    false
                );
                let reset = components::button(ui, tokens, "Reset", ButtonKind::Secondary, true);
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "settings.reset_native_stop",
                    reset.rect,
                    reset.has_focus()
                );
                if reset.clicked() {
                    actions.push(SettingsAction::ResetNativeEngineStop);
                }
            });
        ui.add_space(8.0);
    }
    {
        let mut value = view.continue_where_left_off;
        setting_row(
            ui,
            tokens,
            RowOptions::new("Bring back my last song").description(CONTINUE_DESCRIPTION),
            52.0,
            |ui| {
                if components::toggle(ui, tokens, &mut value, true, "Bring back my last song") {
                    actions.push(SettingsAction::set_bool(KEY_CONTINUE, value));
                }
            },
        );
    }
    if view.continue_where_left_off {
        let mut value = view.continue_where_left_off_paused;
        let reason = view.continue_where_left_off_paused_disabled_reason.as_deref();
        let opts = RowOptions::new("Start it paused").indent();
        let opts = match reason {
            Some(reason) => opts.disabled(reason),
            None => opts,
        };
        setting_row(ui, tokens, opts, 52.0, |ui| {
            if components::toggle(ui, tokens, &mut value, reason.is_none(), "Start it paused") {
                actions.push(SettingsAction::set_bool(KEY_CONTINUE_PAUSED, value));
            }
        });
    }
    {
        let mut value = view.progress_in_taskbar;
        let available = view.platform.has_taskbar_controls();
        let opts = if available {
            RowOptions::new("Song progress on the taskbar button")
        } else {
            RowOptions::new("Song progress on the taskbar button")
                .disabled("Only available on Windows.")
        };
        setting_row(ui, tokens, opts, 52.0, |ui| {
            if components::toggle(
                ui,
                tokens,
                &mut value,
                available,
                "Song progress on the taskbar button",
            ) {
                actions.push(SettingsAction::set_bool(KEY_PROGRESS_IN_TASKBAR, value));
            }
        });
    }
    {
        let mut value = view.low_power_animation;
        let opts = RowOptions::new("Low-power animation").description(
            "Redraw only the moving bars while a song plays. Turn off if parts of the window flicker or look stale.",
        );
        setting_row(ui, tokens, opts, 52.0, |ui| {
            if components::toggle(ui, tokens, &mut value, true, "Low-power animation") {
                actions.push(SettingsAction::set_bool(KEY_LOW_POWER_ANIMATION, value));
            }
        });
    }
    {
        let mut value = view.report_history;
        let opts = RowOptions::new("Add plays to my YouTube history")
            .description("Only while you are signed in. Turn off to listen privately.");
        setting_row(ui, tokens, opts, 52.0, |ui| {
            if components::toggle(ui, tokens, &mut value, true, "Add plays to my YouTube history") {
                actions.push(SettingsAction::set_bool(KEY_REPORT_HISTORY, value));
            }
        });
    }
}

fn integrations_tab(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    let safe = view.safe_storage_available;
    let companion_available = safe;
    {
        let mut value = view.companion_server_enabled;
        let opts = if companion_available {
            RowOptions::new("Remote control by other apps")
        } else {
            RowOptions::new("Remote control by other apps").disabled("Unavailable because your system password manager couldn't be opened. Check it, then restart.")
        };
        setting_row(ui, tokens, opts, 52.0, |ui| {
            if components::toggle(
                ui,
                tokens,
                &mut value,
                companion_available,
                "Remote control by other apps",
            ) {
                actions.push(SettingsAction::set_bool(KEY_COMPANION_ENABLED, value));
            }
        });
    }
    if view.companion_server_enabled && companion_available {
        // Live status.
        egui::Frame::new()
            .fill(tokens.surface.to_color32())
            .corner_radius(CornerRadius::same(6))
            .stroke(crate::widgets::paint::edge(tokens))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                companion_status_block(ui, tokens, &view.companion_status, actions);
            });
        ui.add_space(6.0);
        {
            let mut value = view.companion_server_cors_wildcard_enabled;
            setting_row(
                ui,
                tokens,
                RowOptions::new("Let web pages reach it")
                    .indent()
                    .description("Any site open in your browser could then control VYRO. Leave off unless a tool needs it."),
                52.0,
                |ui| {
                    if components::toggle(ui, tokens, &mut value, true, "Let web pages reach it") {
                        actions.push(SettingsAction::set_bool(KEY_COMPANION_CORS, value));
                    }
                },
            );
        }
        {
            let mut value = view.companion_auth_window_enabled;
            setting_row(
                ui,
                tokens,
                RowOptions::new("Accept a new app")
                    .indent()
                    .description("Closes after one approval, or in five minutes."),
                52.0,
                |ui| {
                    if components::toggle(ui, tokens, &mut value, true, "Accept a new app") {
                        actions.push(SettingsAction::SetCompanionAuthWindowEnabled(value));
                    }
                },
            );
        }
        // Authorized companions table
        let total = ui.available_width();
        let gap = 8.0;
        let stacked_table = total < 460.0;
        let table_width = if stacked_table {
            (total - 14.0).max(160.0)
        } else {
            360.0_f32.min((total * 0.62).floor())
        };
        let label_width = if stacked_table {
            (total - 14.0).max(120.0)
        } else {
            (total - 14.0 - gap - table_width).max(120.0)
        };
        let outer = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.add_space(14.0);
            ui.vertical(|ui| {
                ui.set_width(label_width);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(
                    RichText::new("Apps with access").size(15.0).color(tokens.text.to_color32()),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new("These can control playback until you remove them.")
                            .size(13.0)
                            .color(components::muted_on(tokens, tokens.background.to_color32())),
                    )
                    .wrap(),
                );
                if stacked_table {
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.set_width(table_width);
                        authorized_companions_table(ui, tokens, view, actions);
                    });
                }
            });
            if !stacked_table {
                ui.vertical(|ui| {
                    ui.set_width(table_width);
                    authorized_companions_table(ui, tokens, view, actions);
                });
            }
        });
        let rect = outer.response.rect;
        ui.painter().line_segment(
            [
                Pos2::new(rect.left() + 2.0, rect.top() + 4.0),
                Pos2::new(rect.left() + 2.0, rect.bottom() - 4.0),
            ],
            Stroke::new(1.0, tokens.border.to_color32()),
        );
        ui.add_space(8.0);
    }
    {
        let mut value = view.discord_presence_enabled;
        setting_row(ui, tokens, RowOptions::new("Show my song on Discord"), 52.0, |ui| {
            if components::toggle(ui, tokens, &mut value, true, "Show my song on Discord") {
                actions.push(SettingsAction::set_bool(KEY_DISCORD, value));
            }
        });
    }
    if view.discord_presence_enabled && view.discord_connection_failed {
        let rect_resp = ui.horizontal(|ui| {
            ui.add_space(24.0);
            let danger = components::danger_on(tokens, tokens.background.to_color32());
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
            components::draw_icon(ui.painter(), icon_rect, Icon::Warning, danger);
            ui.add(
                egui::Label::new(
                    RichText::new("VYRO couldn't reach Discord. Open Discord, then try again.")
                        .size(13.5)
                        .color(danger),
                )
                .wrap(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if components::button(ui, tokens, "Retry", ButtonKind::Secondary, true).clicked() {
                    actions.push(SettingsAction::RetryDiscord);
                }
            });
        });
        let _ = rect_resp;
        ui.add_space(6.0);
    }
    {
        let mut value = view.enhanced_media_service_enabled;
        let opts = if view.platform.supports_enhanced_media() {
            RowOptions::new("System media controls")
                .restart()
                .beta()
                .description("Play, pause and skip from the system media panel and keyboard keys.")
        } else {
            RowOptions::new("System media controls").beta().disabled(if view.platform.is_macos() {
                "Not available on macOS."
            } else {
                "Not available on this platform."
            })
        };
        let enabled = view.platform.supports_enhanced_media();
        setting_row(ui, tokens, opts, 52.0, |ui| {
            if components::toggle(ui, tokens, &mut value, enabled, "System media controls") {
                actions.push(SettingsAction::set_bool(KEY_ENHANCED_MEDIA, value));
            }
        });
    }
}

fn companion_status_block(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    status: &CompanionUiStatus,
    actions: &mut Vec<SettingsAction>,
) {
    let bg = tokens.surface.to_color32();
    match status {
        CompanionUiStatus::Disabled => {
            ui.label(
                RichText::new("Companion server is off")
                    .size(13.5)
                    .color(components::muted_on(tokens, bg)),
            );
        }
        CompanionUiStatus::Starting => {
            ui.horizontal(|ui| {
                components::draw_spinner(ui, tokens, 14.0);
                ui.label(
                    RichText::new("Starting companion server…")
                        .size(13.5)
                        .color(tokens.text.to_color32()),
                );
            });
        }
        CompanionUiStatus::Running { .. } => {
            ui.label(
                RichText::new("Companion server is running for apps on this computer only.")
                    .size(13.5)
                    .color(components::success_on(tokens, bg)),
            );
        }
        CompanionUiStatus::Failed { error } => {
            let lower = error.to_ascii_lowercase();
            let message =
                if lower.contains("address already in use") || lower.contains("os error 98") {
                    "Another app is already using the companion server. Close it, then try again."
                        .to_string()
                } else if lower.contains("permission denied") || lower.contains("os error 13") {
                    "Permission denied. Check your firewall or system settings, then try again."
                        .to_string()
                } else {
                    "The companion server couldn't start. Try again.".to_string()
                };
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(message).size(13.5).color(components::danger_on(tokens, bg)),
                    )
                    .wrap(),
                );
                if components::button(ui, tokens, "Retry", ButtonKind::Secondary, true).clicked() {
                    actions.push(SettingsAction::RetryCompanionServer);
                }
            });
        }
    }
}

fn truncate_to_width(ui: &Ui, text: &str, font: FontId, max_width: f32) -> String {
    let full = ui.painter().layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE);
    if full.size().x <= max_width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let width = ui.painter().layout_no_wrap(candidate, font.clone(), Color32::WHITE).size().x;
        if width <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 { "…".into() } else { chars[..lo].iter().collect::<String>() + "…" }
}

fn authorized_companions_table(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    egui::Frame::new()
        .fill(tokens.surface.to_color32())
        .corner_radius(CornerRadius::same(8))
        .stroke(crate::widgets::paint::edge(tokens))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
            let row_w = ui.available_width();
            let gap = 8.0;
            let version_w = 48.0;
            let revoke_w = 28.0;
            let name_w = (row_w - version_w - revoke_w - gap * 2.0).max(100.0);
            let header_color = components::muted_on(tokens, tokens.surface.to_color32());
            let header_font = FontId::proportional(12.5);
            let (header_rect, _) = ui.allocate_exact_size(Vec2::new(row_w, 22.0), Sense::hover());
            ui.painter().text(
                Pos2::new(header_rect.left(), header_rect.center().y),
                Align2::LEFT_CENTER,
                "Companion",
                header_font.clone(),
                header_color,
            );
            ui.painter().text(
                Pos2::new(header_rect.left() + name_w + gap, header_rect.center().y),
                Align2::LEFT_CENTER,
                "Version",
                header_font,
                header_color,
            );
            components::divider(ui, tokens);
            if view.companion_tokens.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("No app has access")
                        .size(13.5)
                        .color(components::muted_on(tokens, tokens.surface.to_color32())),
                );
                ui.add_space(4.0);
            } else {
                for token in &view.companion_tokens {
                    let name = sanitize_app_name(&token.app_name);
                    let (row_rect, row_response) =
                        ui.allocate_exact_size(Vec2::new(row_w, 44.0), Sense::hover());
                    let name_font = FontId::proportional(14.0);
                    let id_font = FontId::proportional(12.5);
                    let version_font = FontId::proportional(13.0);
                    let show_name = truncate_to_width(ui, &name, name_font.clone(), name_w);
                    let show_id = truncate_to_width(ui, &token.app_id, id_font.clone(), name_w);
                    let show_version =
                        truncate_to_width(ui, &token.app_version, version_font.clone(), version_w);
                    let muted = components::muted_on(tokens, tokens.surface.to_color32());
                    let name_x = row_rect.left();
                    let name_y = row_rect.top() + 13.5;
                    let id_y = row_rect.top() + 29.5;
                    ui.painter().text(
                        Pos2::new(name_x, name_y),
                        Align2::LEFT_CENTER,
                        &show_name,
                        name_font,
                        tokens.text.to_color32(),
                    );
                    ui.painter().text(
                        Pos2::new(name_x, id_y),
                        Align2::LEFT_CENTER,
                        &show_id,
                        id_font,
                        muted,
                    );
                    ui.painter().text(
                        Pos2::new(row_rect.left() + name_w + gap, row_rect.center().y),
                        Align2::LEFT_CENTER,
                        &show_version,
                        version_font,
                        muted,
                    );
                    let revoke_rect = Rect::from_center_size(
                        Pos2::new(row_rect.right() - revoke_w / 2.0, row_rect.center().y),
                        Vec2::new(revoke_w, 28.0),
                    );
                    let revoke = ui.interact(
                        revoke_rect,
                        ui.scope_id().with((token.app_id.as_str(), "revoke")),
                        Sense::click(),
                    );
                    revoke.widget_info(|| {
                        WidgetInfo::labeled(Role::Button, true, format!("Revoke {name}"))
                    });
                    let revoke = revoke.hover_tip(format!("Revoke {name}"));
                    if revoke.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        ui.painter().rect_filled(
                            revoke_rect,
                            CornerRadius::same(6),
                            tokens.surface_raised.to_color32(),
                        );
                    }
                    if revoke.has_focus() {
                        let stroke = crate::widgets::style::focus_stroke(tokens);
                        ui.painter().rect_stroke(
                            revoke_rect.shrink(stroke.width * 0.5),
                            CornerRadius::same(6),
                            stroke,
                            StrokeKind::Inside,
                        );
                    }
                    components::draw_icon(
                        ui.painter(),
                        Rect::from_center_size(revoke_rect.center(), Vec2::splat(15.0)),
                        Icon::Trash,
                        tokens.text.to_color32(),
                    );
                    if revoke.clicked() {
                        actions
                            .push(SettingsAction::RevokeCompanion { app_id: token.app_id.clone() });
                    }
                    let truncated = show_name != name
                        || show_id != token.app_id
                        || show_version != token.app_version;
                    if truncated {
                        row_response.hover_tip(format!(
                            "{name}\n{}\nVersion {}",
                            token.app_id, token.app_version
                        ));
                    }
                }
            }
        });
}
fn shortcuts_tab(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut SettingsState,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    if let Some(note) = &view.shortcut_backend_note {
        egui::Frame::new()
            .fill(tokens.surface.to_color32())
            .corner_radius(CornerRadius::same(6))
            .stroke(crate::widgets::paint::edge(tokens))
            .inner_margin(egui::Margin::same(9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(note)
                            .size(13.0)
                            .color(components::warning_on(tokens, tokens.surface.to_color32())),
                    )
                    .wrap(),
                );
            });
        ui.add_space(6.0);
    }
    if let Some(message) = &state.recorder_message {
        let bg = tokens.background.to_color32();
        let color = match message.kind {
            ShortcutRecorderMessageKind::Conflict => components::warning_on(tokens, bg),
            ShortcutRecorderMessageKind::Unsupported => components::danger_on(tokens, bg),
        };
        let text = humanize_accelerator_text(&message.text, view.platform);
        ui.add(egui::Label::new(RichText::new(text).size(13.5).color(color)).wrap());
        ui.add_space(4.0);
    }
    // Capture keyboard events once for the active recorder.
    let mut captured: Option<(ShortcutSlot, String)> = None;
    let mut recorder_handled_key = false;
    if let Some(slot) = state.editing_shortcut {
        let events = ui.input(|i| i.events.clone());
        for event in events {
            if let egui::Event::Key { key, pressed: true, modifiers, .. } = event {
                recorder_handled_key = true;
                if key == egui::Key::Escape {
                    state.editing_shortcut = None;
                    state.recorder_message = None;
                    captured = Some((slot, String::new()));
                    break;
                }
                match format_key_combo(key, modifiers) {
                    Ok(accelerator) => {
                        if let Some(other) = ALL_SHORTCUT_SLOTS.iter().copied().find(|other| {
                            *other != slot
                                && view.shortcuts[other.index()].eq_ignore_ascii_case(&accelerator)
                        }) {
                            state.recorder_message = Some(ShortcutRecorderMessage {
                                kind: ShortcutRecorderMessageKind::Conflict,
                                text: format!(
                                    "This shortcut is already assigned to {}.",
                                    other.label()
                                ),
                            });
                        } else {
                            state.editing_shortcut = None;
                            state.recorder_message = None;
                            captured = Some((slot, accelerator));
                        }
                    }
                    Err(unsupported) => {
                        state.recorder_message = Some(ShortcutRecorderMessage {
                            kind: ShortcutRecorderMessageKind::Unsupported,
                            text: format!(
                                "That key can't be used: {unsupported}. Modifier-only keys, Tab and media keys can't be bound."
                            ),
                        });
                    }
                }
                break;
            }
        }
    }
    if let Some((slot, value)) = captured {
        actions.push(SettingsAction::SetString { key: slot.store_key(), value });
    }
    let mut start_editing: Option<ShortcutSlot> = None;
    let mut rec_clear: Option<ShortcutSlot> = None;
    for slot in ALL_SHORTCUT_SLOTS {
        let failure = view.shortcut_failures[slot.index()].as_ref();
        let editing = state.editing_shortcut == Some(slot);
        let outer = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let label_width = (ui.available_width() - 250.0).max(120.0);
            ui.allocate_ui_with_layout(
                Vec2::new(label_width, 34.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new(slot.label()).size(15.0).color(tokens.text.to_color32()),
                    );
                    if let Some(failure) = failure {
                        let error_rect = Rect::from_min_size(
                            Pos2::new(ui.cursor().min.x + 4.0, ui.cursor().min.y + 9.0),
                            Vec2::splat(15.0),
                        );
                        let color = match failure.kind {
                            ShortcutFailureKind::Unsupported => {
                                components::warning_on(tokens, tokens.background.to_color32())
                            }
                            _ => components::danger_on(tokens, tokens.background.to_color32()),
                        };
                        components::draw_icon(ui.painter(), error_rect, Icon::Warning, color);
                        let hover = ui.interact(
                            error_rect,
                            ui.scope_id().with((slot, "failure")),
                            Sense::hover(),
                        );
                        let failure_hover =
                            humanize_accelerator_text(&failure.message, view.platform);
                        hover.hover_tip(failure_hover);
                        ui.add_space(18.0);
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (clicked_chip, clicked_delete) = keybind_recorder(
                    ui,
                    tokens,
                    slot,
                    &view.shortcuts[slot.index()],
                    editing,
                    view.platform,
                );
                if clicked_chip && !recorder_handled_key {
                    start_editing = Some(slot);
                }
                if clicked_delete {
                    rec_clear = Some(slot);
                }
            });
        });
        let _ = outer;
        if let Some(failure) = failure {
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                let bg = tokens.background.to_color32();
                let (label, color) = match failure.kind {
                    ShortcutFailureKind::Unsupported => {
                        ("Not supported", components::warning_on(tokens, bg))
                    }
                    ShortcutFailureKind::Taken => ("Conflict", components::danger_on(tokens, bg)),
                    ShortcutFailureKind::Invalid => {
                        ("Invalid shortcut", components::danger_on(tokens, bg))
                    }
                    ShortcutFailureKind::Unmappable => {
                        ("Key not supported", components::danger_on(tokens, bg))
                    }
                };
                let message = humanize_accelerator_text(&failure.message, view.platform);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{label}: {message}")).size(13.0).color(color),
                    )
                    .wrap(),
                );
            });
        }
        ui.add_space(2.0);
    }
    if let Some(slot) = start_editing {
        state.editing_shortcut = Some(slot);
        state.recorder_message = None;
    }
    if let Some(slot) = rec_clear {
        state.editing_shortcut = None;
        state.recorder_message = None;
        actions.push(SettingsAction::SetString { key: slot.store_key(), value: String::new() });
    }
}

fn display_accelerator(accel: &str, platform: UiPlatform) -> String {
    let ctrl = if platform.is_macos() { "Cmd" } else { "Ctrl" };
    accel.replace("CmdOrCtrl", ctrl)
}

fn humanize_accelerator_text(text: &str, platform: UiPlatform) -> String {
    let ctrl = if platform.is_macos() { "Cmd" } else { "Ctrl" };
    text.replace("CmdOrCtrl", ctrl)
}

fn keybind_recorder(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    slot: ShortcutSlot,
    current: &str,
    editing: bool,
    platform: UiPlatform,
) -> (bool, bool) {
    let width = 212.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::hover());
    let chip = Rect::from_min_max(rect.min, Pos2::new(rect.right() - 34.0, rect.bottom()));
    let chip_response = ui.interact(chip, ui.scope_id().with((slot, "chip")), Sense::click());
    if chip_response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let shown = if current.is_empty() {
        "None".to_string()
    } else {
        display_accelerator(current, platform)
    };
    chip_response.widget_info(|| {
        WidgetInfo::labeled(Role::Button, true, format!("{} shortcut: {shown}", slot.label()))
    });
    let mut clicked = chip_response.clicked();
    if chip_response.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space))
    {
        clicked = true;
    }
    let bg = crate::widgets::paint::FIELD_FILL;
    crate::widgets::paint::control(ui.painter(), chip, 6.0, bg, tokens);
    let border = if editing || chip_response.has_focus() {
        Stroke::new(2.0, crate::widgets::style::focus_stroke(tokens).color)
    } else {
        Stroke::NONE
    };
    if border != Stroke::NONE {
        ui.painter().rect_stroke(chip, CornerRadius::same(6), border, StrokeKind::Inside);
    }
    let text = if editing {
        if current.is_empty() {
            "Press keys…".to_string()
        } else {
            format!("{shown} · press keys…")
        }
    } else {
        shown
    };
    let ink = if current.is_empty() && !editing {
        components::muted_on(tokens, bg)
    } else {
        tokens.text.to_color32()
    };
    let mut chip_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(chip.shrink2(Vec2::new(8.0, 0.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    chip_ui.add(
        egui::Label::new(RichText::new(text).size(if editing { 13.0 } else { 13.5 }).color(ink))
            .truncate(),
    );
    let delete_rect = Rect::from_min_max(Pos2::new(chip.right(), rect.top()), rect.max);
    let delete = ui.interact(
        delete_rect,
        ui.scope_id().with((slot, "delete")),
        if current.is_empty() { Sense::hover() } else { Sense::click() },
    );
    delete.widget_info(|| {
        WidgetInfo::labeled(
            Role::Button,
            !current.is_empty(),
            format!("Clear {} shortcut", slot.label()),
        )
    });
    let delete_hover = !current.is_empty() && delete.hovered();
    if delete_hover {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(
            delete_rect,
            CornerRadius::same(6),
            tokens.surface_raised.to_color32(),
        );
    }
    if delete.has_focus() && !current.is_empty() {
        let stroke = crate::widgets::style::focus_stroke(tokens);
        ui.painter().rect_stroke(
            delete_rect.shrink(stroke.width * 0.5),
            CornerRadius::same(6),
            stroke,
            StrokeKind::Inside,
        );
    }
    if !current.is_empty() {
        components::draw_icon(
            ui.painter(),
            Rect::from_center_size(delete_rect.center(), Vec2::splat(15.0)),
            Icon::Trash,
            tokens.text.to_color32(),
        );
    }
    if clicked {
        chip_response.request_focus();
    }
    let clear = delete.clicked() && !current.is_empty();
    (clicked, clear)
}

fn format_key_combo(key: egui::Key, modifiers: egui::Modifiers) -> Result<String, String> {
    if matches!(
        key,
        egui::Key::Tab | egui::Key::Copy | egui::Key::Cut | egui::Key::Paste | egui::Key::Escape
    ) {
        return Err(format!("{key:?}"));
    }
    let name = key_name(key)?;
    let mut parts = String::new();
    if modifiers.mac_cmd {
        parts.push_str("Meta+");
    }
    if modifiers.ctrl || (modifiers.command && !modifiers.mac_cmd) {
        parts.push_str("CmdOrCtrl+");
    }
    if modifiers.alt {
        parts.push_str("Alt+");
    }
    if modifiers.shift {
        parts.push_str("Shift+");
    }
    parts.push_str(&name);
    Ok(parts)
}

fn key_name(key: egui::Key) -> Result<String, String> {
    use egui::Key;
    let name = match key {
        Key::Space => "Space".to_string(),
        Key::Enter => "Enter".to_string(),
        Key::ArrowUp => "Up".to_string(),
        Key::ArrowDown => "Down".to_string(),
        Key::ArrowLeft => "Left".to_string(),
        Key::ArrowRight => "Right".to_string(),
        Key::Num0 => "0".to_string(),
        Key::Num1 => "1".to_string(),
        Key::Num2 => "2".to_string(),
        Key::Num3 => "3".to_string(),
        Key::Num4 => "4".to_string(),
        Key::Num5 => "5".to_string(),
        Key::Num6 => "6".to_string(),
        Key::Num7 => "7".to_string(),
        Key::Num8 => "8".to_string(),
        Key::Num9 => "9".to_string(),
        Key::F1 => "F1".to_string(),
        Key::F2 => "F2".to_string(),
        Key::F3 => "F3".to_string(),
        Key::F4 => "F4".to_string(),
        Key::F5 => "F5".to_string(),
        Key::F6 => "F6".to_string(),
        Key::F7 => "F7".to_string(),
        Key::F8 => "F8".to_string(),
        Key::F9 => "F9".to_string(),
        Key::F10 => "F10".to_string(),
        Key::F11 => "F11".to_string(),
        Key::F12 => "F12".to_string(),
        Key::A => "A".to_string(),
        Key::B => "B".to_string(),
        Key::C => "C".to_string(),
        Key::D => "D".to_string(),
        Key::E => "E".to_string(),
        Key::F => "F".to_string(),
        Key::G => "G".to_string(),
        Key::H => "H".to_string(),
        Key::I => "I".to_string(),
        Key::J => "J".to_string(),
        Key::K => "K".to_string(),
        Key::L => "L".to_string(),
        Key::M => "M".to_string(),
        Key::N => "N".to_string(),
        Key::O => "O".to_string(),
        Key::P => "P".to_string(),
        Key::Q => "Q".to_string(),
        Key::R => "R".to_string(),
        Key::S => "S".to_string(),
        Key::T => "T".to_string(),
        Key::U => "U".to_string(),
        Key::V => "V".to_string(),
        Key::W => "W".to_string(),
        Key::X => "X".to_string(),
        Key::Y => "Y".to_string(),
        Key::Z => "Z".to_string(),
        Key::Plus | Key::Equals => "Plus".to_string(),
        Key::Minus => "Minus".to_string(),
        Key::Comma => "Comma".to_string(),
        Key::Period => "Period".to_string(),
        Key::Slash => "Slash".to_string(),
        Key::Semicolon => "Semicolon".to_string(),
        Key::Quote => "Quote".to_string(),
        Key::OpenBracket => "OpenBracket".to_string(),
        Key::CloseBracket => "CloseBracket".to_string(),
        Key::Backslash => "Backslash".to_string(),
        Key::Backtick => "Backtick".to_string(),
        Key::Backspace => "Backspace".to_string(),
        Key::Delete => "Delete".to_string(),
        Key::Home => "Home".to_string(),
        Key::End => "End".to_string(),
        Key::PageUp => "PageUp".to_string(),
        Key::PageDown => "PageDown".to_string(),
        Key::Insert => "Insert".to_string(),
        other => return Err(format!("{other:?}")),
    };
    Ok(name)
}

/// Bounded release-notes block on the About tab.
fn update_notes_block(ui: &mut Ui, tokens: &ThemeTokens, notes: &str) {
    let bg = tokens.background.to_color32();
    let muted = components::muted_on(tokens, bg);
    let width = ui.available_width().clamp(160.0, 520.0);
    ui.add_space(6.0);
    ui.allocate_ui_with_layout(Vec2::new(width, 0.0), Layout::top_down(Align::LEFT), |ui| {
        ui.label(RichText::new("Release notes").size(13.0).color(tokens.text.to_color32()));
        egui::ScrollArea::vertical().max_height(110.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(notes).size(12.5).color(muted)).wrap());
        });
    });
}

fn centered_status_line(ui: &mut Ui, spinner: bool, text: &str, color: Color32) {
    let font = FontId::proportional(13.5);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), color);
    let spinner_w = if spinner { 17.0 } else { 0.0 };
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(galley.size().x + spinner_w, 18.0), Sense::hover());
    if spinner {
        components::draw_icon(
            ui.painter(),
            Rect::from_center_size(
                Pos2::new(rect.left() + 6.5, rect.center().y),
                Vec2::splat(13.0),
            ),
            Icon::Spinner,
            color,
        );
    }
    ui.painter().text(
        Pos2::new(rect.left() + spinner_w, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        font,
        color,
    );
}

fn platform_display(platform: &str) -> String {
    match platform.trim().to_ascii_lowercase().as_str() {
        "linux" => "Linux".into(),
        "macos" | "darwin" => "macOS".into(),
        "windows" | "win32" => "Windows".into(),
        "" => "Unknown".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Unknown".into(),
            }
        }
    }
}

fn interface_display(renderer: &str) -> String {
    let lower = renderer.to_ascii_lowercase();
    if renderer.trim().is_empty()
        || lower.contains("egui")
        || lower.contains("glow")
        || lower.contains("native")
    {
        "Native".into()
    } else {
        renderer.trim().to_string()
    }
}

const RELEASES_URL: &str = "https://github.com/uintptr64/VYRO/releases/latest";
/// Height the update status always takes, so nothing below it moves between states.
const UPDATE_STATUS_HEIGHT: f32 = 76.0;

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// The progress bar with "42%  4.1 of 9.8 MB" under it; `None` fills the bar.
fn update_progress_bar(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    progress: Option<(u64, u64)>,
    muted: Color32,
) {
    let width = ui.available_width().min(320.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 6.0), Sense::hover());
    let fraction =
        progress.map_or(1.0, |(done, total)| done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
    let percent = (fraction * 100.0).floor();
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, "Update download")
    });
    let round = egui::CornerRadius::same(3);
    ui.painter().rect_filled(rect, round, muted.gamma_multiply(0.3));
    let filled = Rect::from_min_size(rect.min, Vec2::new(rect.width() * fraction, rect.height()));
    ui.painter().rect_filled(filled, round, tokens.accent_start.to_color32());
    ui.add_space(6.0);
    let detail = progress.map_or_else(
        || "Download complete".to_owned(),
        |(done, total)| {
            format!("{percent:.0}%  \u{b7}  {:.1} of {:.1} MB", megabytes(done), megabytes(total))
        },
    );
    centered_status_line(ui, false, &detail, muted);
}

/// Version, one action and the state in plain words.
fn update_panel(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    let bg = tokens.background.to_color32();
    let muted = components::muted_on(tokens, bg);
    let danger = components::danger_on(tokens, bg);
    let state = view.update_state;
    let version = view.update_available_version.as_deref();
    let named = version.map_or_else(|| "The update".to_owned(), |v| format!("VYRO {v}"));
    centered_status_line(ui, false, &format!("Version {}", view.about.version), muted);
    ui.add_space(8.0);
    let (label, action, enabled) = match state {
        UpdateViewState::Downloaded => ("Restart now", SettingsAction::RestartToUpdate, true),
        UpdateViewState::Error => ("Try again", SettingsAction::CheckForUpdates, true),
        UpdateViewState::Failed => ("Try again", SettingsAction::RetryUpdate, true),
        UpdateViewState::Checking | UpdateViewState::Available | UpdateViewState::Verifying => {
            ("Check for updates", SettingsAction::CheckForUpdates, false)
        }
        UpdateViewState::Idle | UpdateViewState::NotAvailable => {
            ("Check for updates", SettingsAction::CheckForUpdates, true)
        }
    };
    let kind = if state == UpdateViewState::Downloaded {
        ButtonKind::Primary
    } else {
        ButtonKind::Secondary
    };
    if components::icon_text_button(ui, tokens, Icon::Update, label, kind, enabled).clicked() {
        actions.push(action);
    }
    ui.add_space(8.0);
    let width = ui.available_width().min(520.0);
    ui.allocate_ui_with_layout(
        Vec2::new(width, UPDATE_STATUS_HEIGHT),
        Layout::top_down(Align::Center),
        |ui| {
            ui.set_min_height(UPDATE_STATUS_HEIGHT);
            match state {
                UpdateViewState::Idle => {}
                UpdateViewState::Checking => {
                    centered_status_line(ui, true, "Checking for updates…", muted);
                }
                UpdateViewState::Available => {
                    centered_status_line(ui, false, &format!("Downloading {named}…"), muted);
                    ui.add_space(8.0);
                    let progress = view.update_progress.unwrap_or((0, 0));
                    if progress.1 > 0 {
                        update_progress_bar(ui, tokens, Some(progress), muted);
                    }
                }
                UpdateViewState::Verifying => {
                    centered_status_line(ui, true, "Verifying the download…", muted);
                    ui.add_space(8.0);
                    update_progress_bar(ui, tokens, None, muted);
                }
                UpdateViewState::NotAvailable => {
                    centered_status_line(ui, false, "You're up to date", muted);
                }
                UpdateViewState::Downloaded => {
                    let ready = format!("Ready: {named}. Restart now");
                    centered_status_line(ui, false, &ready, muted);
                    ui.add_space(4.0);
                    centered_status_line(ui, false, "Or it installs when you close VYRO.", muted);
                }
                UpdateViewState::Failed => {
                    let text = format!("{named} didn't install. VYRO won't retry on its own.");
                    centered_status_line(ui, false, &text, danger);
                    ui.add_space(8.0);
                    if components::icon_text_button(
                        ui,
                        tokens,
                        Icon::Info,
                        "Download from GitHub",
                        ButtonKind::Secondary,
                        true,
                    )
                    .clicked()
                    {
                        actions.push(SettingsAction::OpenUrl(RELEASES_URL.to_owned()));
                    }
                }
                UpdateViewState::Error => {
                    centered_status_line(ui, false, "The update didn't work.", danger);
                    if let Some(error) = view.update_error.as_deref().filter(|e| !e.is_empty()) {
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(RichText::new(error).size(12.5).color(danger)).wrap(),
                        );
                    }
                }
            }
        },
    );
    if let Some(notes) = view.update_release_notes.as_deref().filter(|n| !n.trim().is_empty())
        && version.is_some()
    {
        update_notes_block(ui, tokens, notes);
    }
}

fn about_tab(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    let bg = tokens.background.to_color32();
    let muted = components::muted_on(tokens, bg);
    let available = ui.available_size();
    ui.allocate_ui_with_layout(available, Layout::top_down(Align::Center), |ui| {
        ui.add_space(8.0);
        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(128.0), Sense::hover());
        let center = logo_rect.center();
        let mark = Rect::from_center_size(center, Vec2::splat(112.0));
        components::draw_logo(ui.painter(), mark);
        ui.add_space(10.0);
        ui.label(RichText::new(PRODUCT_TITLE).size(24.0).family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold)).color(tokens.text.to_color32()));
        ui.add_space(8.0);
        ui.label(RichText::new("Based on YTMDesktop, GPL-3.0").size(14.5).color(muted));
        ui.add_space(12.0);
        if let Some(reason) = &view.update_disabled_reason {
            let _ = components::icon_text_button(
                ui,
                tokens,
                Icon::Update,
                "Check for updates",
                ButtonKind::Secondary,
                false,
            );
            ui.add_space(4.0);
            let lower = reason.to_ascii_lowercase();
            if lower.contains("not configured") {
                ui.label(RichText::new("Automatic updates are off").size(13.5).color(muted));
                ui.label(
                    RichText::new("Updates are not set up for this build.").size(13.5).color(muted),
                );
            } else {
                ui.label(RichText::new("Automatic updates are off").size(13.5).color(muted));
                let platform = reason
                    .split_once(':')
                    .map(|(_, value)| platform_display(value))
                    .unwrap_or_else(|| "this platform".into());
                ui.label(
                    RichText::new(format!("Not supported on {platform}.")).size(13.5).color(muted),
                );
            }
        } else {
            update_panel(ui, tokens, view, actions);
        }
        ui.add_space(8.0);
        if components::icon_text_button(
            ui,
            tokens,
            Icon::Info,
            "What's new",
            ButtonKind::Secondary,
            true,
        )
        .clicked()
        {
            actions.push(SettingsAction::ShowWhatsNew);
        }
        if view.platform.is_windows() {
            ui.add_space(8.0);
            ui.label(RichText::new("The Start menu shortcut carries the app identity VYRO.Desktop. The installer creates it; for the portable build you can create or remove it here.").size(13.0).color(muted));
            ui.add_space(4.0);
            if components::icon_text_button(
                ui,
                tokens,
                Icon::Update,
                "Create Start menu shortcut",
                ButtonKind::Secondary,
                true,
            )
            .clicked()
            {
                actions.push(SettingsAction::InstallStartMenuShortcut);
            }
            ui.add_space(2.0);
            if components::icon_text_button(
                ui,
                tokens,
                Icon::Update,
                "Remove Start menu shortcut",
                ButtonKind::Secondary,
                true,
            )
            .clicked()
            {
                actions.push(SettingsAction::RemoveStartMenuShortcut);
            }
        }
        ui.add_space(12.0);
        let commit = view
            .about
            .commit
            .as_deref()
            .map(|c| c.chars().take(7).collect::<String>())
            .unwrap_or_else(|| "None".into());
        let branch = view.about.branch.clone().unwrap_or_else(|| "None".into());
        let info_width = ui.available_width().clamp(160.0, 230.0);
        ui.allocate_ui_with_layout(Vec2::new(info_width, 0.0), Layout::top_down(Align::LEFT), |ui| {
            for line in [
                format!("Version: {}", view.about.version),
                format!("Build: {}", view.about.variant),
                format!("Branch: {branch}"),
                format!("Commit: {commit}"),
            ] {
                ui.label(RichText::new(line).size(13.5).color(muted));
            }
            ui.add_space(4.0);
            components::divider(ui, tokens);
            ui.add_space(4.0);
            for line in [
                format!("Platform: {}", platform_display(&view.about.platform)),
                format!("Interface: {}", interface_display(&view.about.renderer)),
                "License: GNU GPL-3.0-only".to_string(),
            ] {
                ui.label(RichText::new(line).size(13.5).color(muted));
            }
        });
        ui.add_space(8.0);
        if components::icon_text_button(
            ui,
            tokens,
            Icon::Info,
            "Copy build info",
            ButtonKind::Secondary,
            true,
        )
        .clicked()
        {
            actions.push(SettingsAction::CopyBuildInfo);
        }
    });
}

/// Centred Settings panel size inside the dimmed page area; clamps to fit at
/// small window sizes and never extends over the player bar (`dim` excludes it).
pub fn settings_modal_rect(dim: Rect) -> Rect {
    let margin = 12.0;
    let width = (dim.width() - margin * 2.0).clamp(320.0, 800.0).min(dim.width().max(1.0));
    let height = (dim.height() - margin * 2.0).clamp(240.0, 600.0).min(dim.height().max(1.0));
    Rect::from_center_size(dim.center(), Vec2::new(width, height))
}

/// [`settings_modal_rect`], made shorter when the panel would sit on the toasts.
pub fn settings_modal_rect_clear_of(dim: Rect, toasts: Option<Rect>) -> Rect {
    let panel = settings_modal_rect(dim);
    let Some(toasts) = toasts.filter(|toasts| toasts.intersects(panel)) else {
        return panel;
    };
    // Never give up more than half of the page to a tall stack of toasts.
    let bottom = toasts.top().max(dim.center().y);
    settings_modal_rect(Rect::from_min_max(dim.min, Pos2::new(dim.right(), bottom)))
}

/// Renders Settings as an in-window modal: dims `dim` (the page area, keeping
/// the player bar uncovered), centres the panel and clamps it to `dim` so it
/// fits at 100 %, 150 % and the minimum window size.
pub fn show_settings_modal(
    ctx: &egui::Context,
    tokens: &ThemeTokens,
    state: &mut SettingsState,
    view: &SettingsView,
    dim: Rect,
) -> Vec<SettingsAction> {
    let scrim_layer =
        egui::LayerId::new(egui::Order::Middle, egui::Id::unique("ytm-settings-scrim"));
    ctx.layer_painter(scrim_layer).rect_filled(
        dim,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(0, 0, 0, 170),
    );
    let toasts = ctx.data(|data| data.get_temp::<Rect>(egui::Id::unique(TOAST_STACK_ID)));
    let panel = settings_modal_rect_clear_of(dim, toasts);
    let area_id = egui::Id::unique("ytm-settings-modal");
    let response = egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .fixed_pos(panel.min)
        .show(ctx, |ui| {
            ui.set_min_size(panel.size());
            ui.set_max_size(panel.size());
            ui.set_clip_rect(panel);
            show_settings(ui, tokens, state, view)
        });
    ctx.memory_mut(|memory| memory.set_modal_layer(response.response.layer_id));
    // A thin grey line keeps the window from blending into the dimmed page.
    ctx.layer_painter(response.response.layer_id).rect_stroke(
        panel,
        CornerRadius::ZERO,
        Stroke::new(1.0, tokens.border_strong.to_color32()),
        StrokeKind::Inside,
    );
    response.inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_or_unknown_settings_tabs_fall_back_to_general() {
        assert_eq!(SettingsTab::from_name("General"), SettingsTab::General);
        assert_eq!(SettingsTab::from_name("playback"), SettingsTab::Playback);
        assert_eq!(SettingsTab::from_name("Appearance"), SettingsTab::General);
        assert_eq!(SettingsTab::from_name("appearance"), SettingsTab::General);
        assert_eq!(SettingsTab::from_name("nope"), SettingsTab::General);
    }

    #[test]
    fn the_settings_panel_ends_above_the_toasts_it_would_cover() {
        for (width, height) in [(1216.0, 643.0), (973.0, 498.0), (811.0, 402.0)] {
            let dim = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height));
            let toasts = Rect::from_min_max(
                Pos2::new(width - 376.0, height - 100.0),
                Pos2::new(width - 16.0, height - 14.0),
            );
            let panel = settings_modal_rect_clear_of(dim, Some(toasts));
            assert!(!panel.intersects(toasts), "{width}x{height}: {panel:?}");
            assert!(dim.contains_rect(panel), "{width}x{height}: {panel:?}");
            assert_eq!(settings_modal_rect_clear_of(dim, None), settings_modal_rect(dim));
        }
    }

    #[test]
    fn escape_closes_the_settings_window() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView::default();
        let mut state = SettingsState::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            actions = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        assert!(actions.contains(&SettingsAction::Close));
    }

    #[test]
    fn key_names_follow_the_original_grammar() {
        use egui::{Key, Modifiers};
        let none = Modifiers::default();
        assert_eq!(format_key_combo(Key::Space, none).unwrap(), "Space");
        assert_eq!(format_key_combo(Key::ArrowUp, none).unwrap(), "Up");
        assert_eq!(format_key_combo(Key::A, none).unwrap(), "A");
        assert_eq!(
            format_key_combo(
                Key::Space,
                Modifiers { ctrl: true, command: true, alt: true, shift: true, mac_cmd: false }
            )
            .unwrap(),
            "CmdOrCtrl+Alt+Shift+Space"
        );
        assert!(format_key_combo(Key::Tab, none).is_err());
    }

    #[test]
    fn f1_to_f12_are_bindable_shortcuts() {
        use egui::{Key, Modifiers};
        let none = Modifiers::default();
        let expected = [
            (Key::F1, "F1"),
            (Key::F2, "F2"),
            (Key::F3, "F3"),
            (Key::F4, "F4"),
            (Key::F5, "F5"),
            (Key::F6, "F6"),
            (Key::F7, "F7"),
            (Key::F8, "F8"),
            (Key::F9, "F9"),
            (Key::F10, "F10"),
            (Key::F11, "F11"),
            (Key::F12, "F12"),
        ];
        for (key, name) in expected {
            assert_eq!(format_key_combo(key, none).unwrap(), name);
            assert_eq!(
                format_key_combo(key, Modifiers { ctrl: true, command: true, ..none }).unwrap(),
                format!("CmdOrCtrl+{name}")
            );
        }
    }

    #[test]
    fn keybind_recorder_click_edits_and_trash_clears_without_touching_other_slots() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tokens = crate::theme::ThemeTokens::dark();
        let area = egui::pos2(20.0, 20.0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0));
        let run = |time: f64, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut outcome = (false, false);
            let rect = egui::Rect::from_min_size(area, egui::vec2(300.0, 80.0));
            let mut out = ctx.run_ui(input, |ui| {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                outcome = keybind_recorder(
                    &mut child,
                    &tokens,
                    ShortcutSlot::PlayPause,
                    "Space",
                    false,
                    UiPlatform::Windows,
                );
            });
            let nodes = out
                .platform_output
                .accesskit_update
                .as_ref()
                .map(|update| {
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| {
                            let label = node.label();
                            let bounds = node.bounds()?;
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                                egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                            );
                            label.map(|label| (label.to_owned(), rect))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            out.textures_delta.clear();
            (outcome, nodes)
        };
        let (_, nodes) = run(0.0, Vec::new());
        let labels: Vec<String> = nodes.iter().map(|(label, _)| label.clone()).collect();
        let chip = nodes
            .iter()
            .find(|(label, _)| label.contains("Play/Pause shortcut"))
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("chip node; labels {labels:?}"));
        let delete = nodes
            .iter()
            .find(|(label, _)| label.contains("Clear Play/Pause shortcut"))
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("delete node; labels {labels:?}"));
        let click_node = |base: f64, pos: egui::Pos2| {
            let _ = run(
                base,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
            );
            run(
                base + 0.01,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                }],
            )
            .0
        };
        let (edit, clear) = click_node(0.01, chip.center());
        assert!(edit, "clicking the chip should start editing");
        assert!(!clear);
        let (edit, clear) = click_node(0.03, delete.center());
        assert!(clear, "clicking the trash button should clear");
        assert!(!edit);
    }

    #[test]
    fn escape_in_active_recorder_clears_binding_and_keeps_settings_open() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let mut view = SettingsView::default();
        view.shortcuts[ShortcutSlot::PlayPause.index()] = "Space".into();
        let mut state = SettingsState {
            active_tab: SettingsTab::Shortcuts,
            editing_shortcut: Some(ShortcutSlot::PlayPause),
            ..SettingsState::default()
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            actions = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        assert!(state.editing_shortcut.is_none());
        assert!(
            actions.contains(&SettingsAction::SetString {
                key: "shortcuts.playPause",
                value: String::new(),
            }),
            "actions were {actions:?}"
        );
        assert!(
            !actions.contains(&SettingsAction::Close),
            "Escape while recording must not close settings: {actions:?}"
        );
    }

    #[test]
    fn space_in_active_recorder_binds_shortcut_and_finishes_editing() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tokens = crate::theme::ThemeTokens::dark();
        let mut view = SettingsView::default();
        view.shortcuts[ShortcutSlot::PlayPause.index()] = "Space".into();
        let mut state =
            SettingsState { active_tab: SettingsTab::Shortcuts, ..SettingsState::default() };
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        let run = |state: &mut SettingsState, time: f64, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let rect = egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(360.0, 260.0));
            let mut out = ctx.run_ui(input, |ui| {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::top_down(egui::Align::LEFT)),
                );
                shortcuts_tab(&mut child, &tokens, state, &view, &mut actions);
            });
            let nodes = out
                .platform_output
                .accesskit_update
                .as_ref()
                .map(|update| {
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| {
                            let label = node.label()?;
                            let bounds = node.bounds()?;
                            Some((
                                label.to_owned(),
                                egui::Rect::from_min_max(
                                    egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                                    egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                                ),
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            out.textures_delta.clear();
            (actions, nodes)
        };
        let (_, nodes) = run(&mut state, 0.0, Vec::new());
        let chip = nodes
            .iter()
            .find(|(label, _)| label.contains("Play/Pause shortcut"))
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("missing chip; labels {nodes:?}"));
        run(
            &mut state,
            0.01,
            vec![
                egui::Event::PointerMoved(chip.center()),
                egui::Event::PointerButton {
                    pos: chip.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run(
            &mut state,
            0.02,
            vec![egui::Event::PointerButton {
                pos: chip.center(),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_eq!(state.editing_shortcut, Some(ShortcutSlot::PlayPause));
        let (actions, _) = run(
            &mut state,
            0.05,
            vec![egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            actions.contains(&SettingsAction::SetString {
                key: "shortcuts.playPause",
                value: "Space".into(),
            }),
            "Space should bind the recorder: {actions:?}"
        );
        assert_eq!(state.editing_shortcut, None, "recorder must not reopen editing");
        assert!(!actions.contains(&SettingsAction::Close));
    }

    #[test]
    fn settings_modal_has_a_thin_border() {
        for tokens in [ThemeTokens::dark(), ThemeTokens::dark().with_high_contrast(true)] {
            let ctx = egui::Context::default();
            let view = SettingsView::default();
            let mut state = SettingsState::default();
            let dim = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0));
            let input =
                egui::RawInput { screen_rect: Some(dim), time: Some(0.0), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                let _ = show_settings_modal(ui.ctx(), &tokens, &mut state, &view, dim);
            });
            out.textures_delta.clear();
            let panel = settings_modal_rect(dim);
            let expected = tokens.border_strong.to_color32();
            fn walk(shape: &egui::Shape, panel: Rect, expected: Color32, found: &mut bool) {
                match shape {
                    egui::Shape::Rect(r)
                        if (r.rect.min - panel.min).length() < 0.01
                            && (r.rect.max - panel.max).length() < 0.01
                            && r.stroke.width == 1.0
                            && r.stroke.color == expected =>
                    {
                        *found = true;
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, panel, expected, found);
                        }
                    }
                    _ => {}
                }
            }
            let mut found = false;
            for clipped in &out.shapes {
                walk(&clipped.shape, panel, expected, &mut found);
            }
            assert!(found, "no 1 px panel border in {tokens:?}");
        }
    }

    #[test]
    fn settings_modal_fits_and_stays_above_player_bar() {
        let dim = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1280.0, 726.0));
        let panel = settings_modal_rect(dim);
        assert_eq!(panel.size(), Vec2::new(800.0, 600.0));
        assert!(panel.min.y >= dim.min.y && panel.max.y <= dim.max.y);
        // Minimum 880x560 window minus the 74 px player bar.
        let dim = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(880.0, 486.0));
        let panel = settings_modal_rect(dim);
        assert!(panel.min.y >= 0.0 && panel.max.y <= dim.max.y);
        assert!(panel.min.x >= 0.0 && panel.max.x <= dim.max.x);
        // Smaller than the preferred panel: still fully inside the dim rect.
        let dim = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(400.0, 300.0));
        let panel = settings_modal_rect(dim);
        assert!(panel.max.y <= 300.0 && panel.max.x <= 400.0);
    }
    #[test]
    fn settings_content_column_is_centred_in_a_wide_window() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView::default();
        let mut state = SettingsState::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        let card_fill = tokens.surface_alt.to_color32();
        fn find_card(shape: &egui::Shape, fill: Color32, found: &mut Option<Rect>) {
            match shape {
                egui::Shape::Rect(rect)
                    if rect.fill == fill
                        && rect.rect.width() > 600.0
                        && rect.rect.height() > 100.0 =>
                {
                    *found = Some(rect.rect);
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        find_card(shape, fill, found);
                    }
                }
                _ => {}
            }
        }
        let mut card = None;
        for clipped in &out.shapes {
            find_card(&clipped.shape, card_fill, &mut card);
        }
        let card = card.expect("settings card");
        let content_center = 220.0_f32 + (1280.0 - 220.0) * 0.5;
        assert!(
            (card.center().x - content_center).abs() <= 1.0,
            "card {card:?} is not centred in the content area"
        );
    }

    #[test]
    fn selected_tab_red_mark_is_inset_from_the_sidebar_edge() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView::default();
        let mut state = SettingsState::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        let accent = tokens.accent.to_color32();
        let mut min_x = f32::INFINITY;
        fn walk_meshes(shape: &egui::Shape, accent: Color32, min_x: &mut f32) {
            match shape {
                egui::Shape::Mesh(mesh) => {
                    for vertex in &mesh.vertices {
                        if vertex.color == accent {
                            *min_x = min_x.min(vertex.pos.x);
                        }
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk_meshes(shape, accent, min_x);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk_meshes(&clipped.shape, accent, &mut min_x);
        }
        assert!(min_x.is_finite(), "selected tab mark not painted");
        assert!(
            (8.0..=14.0).contains(&min_x),
            "selected tab mark starts at x={min_x}, inside the sidebar padding"
        );
    }

    #[test]
    fn graphics_mode_choices_share_one_row() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView { platform: UiPlatform::Windows, ..SettingsView::default() };
        let mut state =
            SettingsState { active_tab: SettingsTab::General, ..SettingsState::default() };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        let nodes = out
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        let label = node.label()?;
                        let bounds = node.bounds()?;
                        Some((
                            label.to_owned(),
                            egui::Rect::from_min_max(
                                egui::Pos2::new(bounds.x0 as f32, bounds.y0 as f32),
                                egui::Pos2::new(bounds.x1 as f32, bounds.y1 as f32),
                            ),
                        ))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut pills = Vec::new();
        for label in ["Automatic", "Composition", "Classic", "OpenGL"] {
            let rect =
                nodes.iter().find(|(name, _)| name == label).map(|(_, rect)| *rect).unwrap_or_else(
                    || {
                        panic!(
                            "missing {label}: {:?}",
                            nodes.iter().map(|(n, _)| n).collect::<Vec<_>>()
                        )
                    },
                );
            pills.push((label, rect));
        }
        let row_y = pills[0].1.center().y;
        for (label, rect) in &pills {
            assert!(
                (rect.center().y - row_y).abs() <= 1.0,
                "{label} wrapped onto another row: {pills:?}"
            );
            assert!(rect.left() >= 0.0 && rect.right() <= 800.0, "{label}: {rect:?}");
        }
        for pair in pills.windows(2) {
            assert!(pair[0].1.right() <= pair[1].1.left() + 0.5, "choices overlap: {:?}", pills);
        }
    }

    #[test]
    fn general_tab_keeps_other_controls_without_song_notification_row() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView { platform: UiPlatform::Linux, ..SettingsView::default() };
        let mut state =
            SettingsState { active_tab: SettingsTab::General, ..SettingsState::default() };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut texts);
        }
        for expected in
            ["Keep playing in the tray when closed", "Open VYRO at sign-in", "Tray icon colour"]
        {
            assert!(texts.iter().any(|text| text == expected), "missing {expected}: {texts:?}");
        }
        assert!(
            !texts.iter().any(|text| text.contains("next song starts")),
            "removed notification row is still rendered: {texts:?}"
        );
    }

    #[test]
    fn playback_tab_shows_the_history_row_with_its_description() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView::default();
        let mut state = SettingsState::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 1200.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 1200.0));
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::top_down(egui::Align::LEFT)),
            );
            playback_tab(&mut child, &tokens, &mut state, &view, &mut Vec::new());
        });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut texts);
        }
        assert!(texts.iter().any(|text| text == "Add plays to my YouTube history"), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|text| text == "Only while you are signed in. Turn off to listen privately."),
            "{texts:?}"
        );
    }

    #[test]
    fn about_tab_says_updates_are_not_set_up_and_disables_check() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = SettingsView {
            update_disabled_reason: Some("updates not configured".into()),
            ..SettingsView::default()
        };
        let mut state =
            SettingsState { active_tab: SettingsTab::About, ..SettingsState::default() };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|text| text == "Updates are not set up for this build."),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.to_ascii_lowercase().contains("couldn't check")),
            "{texts:?}"
        );
    }
    fn rendered_texts(platform: UiPlatform, view: &SettingsView) -> Vec<String> {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let mut state =
            SettingsState { active_tab: SettingsTab::About, ..SettingsState::default() };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut view = view.clone();
        view.platform = platform;
        let mut out = ctx.run_ui(input, |ui| {
            let _ = show_settings(ui, &tokens, &mut state, &view);
        });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn about_tab_starts_idle_ready_without_spinner_or_checking_text() {
        let view = SettingsView {
            update_disabled_reason: None,
            update_source_github: true,
            update_state: UpdateViewState::Idle,
            ..SettingsView::default()
        };
        let texts = rendered_texts(UiPlatform::Windows, &view);
        assert!(texts.iter().any(|text| text == "Check for updates"), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.contains("Checking for updates")),
            "idle must not render the checking state: {texts:?}"
        );
        assert!(!texts.iter().any(|text| text.contains("You're up to date")), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("Couldn't check")), "{texts:?}");
    }

    #[test]
    fn about_tab_shows_clear_progress_and_results() {
        let checking = rendered_texts(
            UiPlatform::Windows,
            &SettingsView {
                update_disabled_reason: None,
                update_source_github: true,
                update_state: UpdateViewState::Checking,
                ..SettingsView::default()
            },
        );
        assert!(checking.iter().any(|text| text == "Check for updates"), "{checking:?}");
        assert!(checking.iter().any(|text| text == "Checking for updates…"), "{checking:?}");

        let available = rendered_texts(
            UiPlatform::Windows,
            &SettingsView {
                update_disabled_reason: None,
                update_source_github: true,
                update_state: UpdateViewState::Available,
                update_available_version: Some("0.9.0".into()),
                ..SettingsView::default()
            },
        );
        assert!(available.iter().any(|text| text == "Check for updates"), "{available:?}");
        assert!(available.iter().any(|text| text == "Downloading VYRO 0.9.0…"), "{available:?}");

        let downloading = rendered_texts(
            UiPlatform::Windows,
            &SettingsView {
                update_disabled_reason: None,
                update_state: UpdateViewState::Available,
                update_progress: Some((3 * 1_048_576, 10 * 1_048_576)),
                ..SettingsView::default()
            },
        );
        let detail = "30%  \u{b7}  3.0 of 10.0 MB";
        assert!(downloading.iter().any(|text| text == detail), "{downloading:?}");

        let failed = rendered_texts(
            UiPlatform::Windows,
            &SettingsView {
                update_disabled_reason: None,
                update_state: UpdateViewState::Failed,
                update_available_version: Some("0.9.0".into()),
                ..SettingsView::default()
            },
        );
        for expected in ["Try again", "Download from GitHub"] {
            assert!(failed.iter().any(|text| text == expected), "{failed:?}");
        }

        let not_available = rendered_texts(
            UiPlatform::Windows,
            &SettingsView {
                update_disabled_reason: None,
                update_source_github: true,
                update_state: UpdateViewState::NotAvailable,
                ..SettingsView::default()
            },
        );
        assert!(not_available.iter().any(|text| text == "Check for updates"), "{not_available:?}");
        assert!(not_available.iter().any(|text| text == "You're up to date"), "{not_available:?}");
    }

    #[test]
    fn about_tab_shows_update_states_without_a_token_field() {
        let view = SettingsView {
            update_disabled_reason: None,
            update_source_github: true,
            update_state: UpdateViewState::Error,
            update_error: Some("the update feed answered with HTTP 404".into()),
            ..SettingsView::default()
        };
        let texts = rendered_texts(UiPlatform::Windows, &view);
        for expected in ["Try again", "The update didn't work."] {
            assert!(texts.iter().any(|text| text == expected), "missing {expected:?}: {texts:?}");
        }
        assert!(texts.iter().any(|text| text.contains("HTTP 404")), "{texts:?}");
        for forbidden in [
            "GitHub update access",
            "Save token",
            "Clear token",
            "GitHub token needed to check for updates",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(forbidden)),
                "token UI must be gone ({forbidden:?}): {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text.contains("Token:")), "{texts:?}");

        let view = SettingsView {
            update_disabled_reason: None,
            update_source_github: true,
            update_state: UpdateViewState::Downloaded,
            update_available_version: Some("0.8.2".into()),
            update_release_notes: Some("## VYRO 0.8.2\n- GitHub updates".into()),
            ..SettingsView::default()
        };
        let texts = rendered_texts(UiPlatform::Windows, &view);
        for expected in ["Restart now", "Ready: VYRO 0.8.2. Restart now", "Release notes"] {
            assert!(texts.iter().any(|text| text == expected), "missing {expected:?}: {texts:?}");
        }
        assert!(texts.iter().any(|text| text.contains("GitHub updates")));
        assert!(!texts.iter().any(|text| text.contains("GitHub update access")), "{texts:?}");
    }
}
