//! Crash, offline and splash-style full-window screens.

use egui::{
    Align, CornerRadius, Layout, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui, Vec2,
};

use super::components::{self, ButtonKind, Icon};
use super::model::{CrashView, OfflineView};
use crate::theme::ThemeTokens;

/// Actions emitted by the crash screen (F344).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashAction {
    /// Copy the crash report and exit.
    CopyAndExit,
    /// Exit without copying.
    Exit,
    /// Development builds only: copy and continue.
    CopyAndContinue,
    /// Development builds only: continue without copying.
    Continue,
}

/// Renders the crash screen (spec §24, F342–F344).
pub fn show_crash(ui: &mut Ui, tokens: &ThemeTokens, view: &CrashView) -> Vec<CrashAction> {
    components::install_system_fallback_fonts(ui.ctx());
    components::fill_background(ui, tokens);
    let mut actions = Vec::new();
    let bg = tokens.background.to_color32();
    let compact = ui.max_rect().height() < 380.0 || ui.max_rect().width() < 560.0;
    let margin = if compact { 10.0 } else { 20.0 };
    let inner = ui.max_rect().shrink(margin);
    let button_h = if view.dev_build { 68.0 } else { 34.0 };
    let button_rect =
        Rect::from_min_max(Pos2::new(inner.left(), inner.bottom() - button_h), inner.max);
    let content_rect =
        Rect::from_min_max(inner.min, Pos2::new(inner.right(), button_rect.top() - 6.0));
    let mut root = ui.new_child(
        egui::UiBuilder::new().max_rect(content_rect).layout(Layout::top_down(Align::LEFT)),
    );
    root.spacing_mut().item_spacing = Vec2::new(8.0, if compact { 4.0 } else { 8.0 });
    root.label(
        RichText::new("VYRO stopped unexpectedly")
            .size(if compact { 20.0 } else { 24.0 })
            .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
            .color(components::danger_on(tokens, bg)),
    );
    root.label(
        RichText::new(
            "Something went wrong and VYRO had to stop. You can copy the report for a bug description, then start again.",
        )
        .size(if compact { 13.0 } else { 14.0 })
        .color(components::muted_on(tokens, bg)),
    );
    root.label(
        RichText::new("About this computer:")
            .size(if compact { 13.0 } else { 13.5 })
            .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::SemiBold))
            .color(tokens.text.to_color32()),
    );
    for line in &view.environment {
        root.label(RichText::new(line).size(13.0).monospace().color(tokens.text.to_color32()));
    }
    root.add(
        egui::Label::new(
            RichText::new(&view.message)
                .size(if compact { 13.0 } else { 13.5 })
                .monospace()
                .color(tokens.text.to_color32()),
        )
        .wrap(),
    );
    egui::Frame::new()
        .fill(tokens.surface.to_color32())
        .corner_radius(CornerRadius::same(4))
        .stroke(crate::widgets::paint::edge(tokens))
        .inner_margin(egui::Margin::same(if compact { 6 } else { 8 }))
        .show(&mut root, |ui| {
            ui.set_width(ui.available_width());
            let stack_height = (ui.available_height() - 2.0).max(28.0);
            ScrollArea::vertical()
                .id_salt("crash-stack")
                .auto_shrink([false, false])
                .max_height(stack_height)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&view.stack)
                                .size(13.0)
                                .monospace()
                                .color(components::muted_on(tokens, tokens.surface.to_color32())),
                        )
                        .wrap(),
                    );
                });
        });
    let mut buttons = ui.new_child(
        egui::UiBuilder::new().max_rect(button_rect).layout(Layout::top_down(Align::LEFT)),
    );
    buttons.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
    buttons.horizontal(|ui| {
        if components::button(ui, tokens, "Copy report and quit", ButtonKind::Primary, true)
            .clicked()
        {
            actions.push(CrashAction::CopyAndExit);
        }
        if components::button(ui, tokens, "Exit", ButtonKind::Secondary, true).clicked() {
            actions.push(CrashAction::Exit);
        }
    });
    if view.dev_build {
        buttons.horizontal(|ui| {
            if components::button(
                ui,
                tokens,
                "Copy report and continue",
                ButtonKind::Secondary,
                true,
            )
            .clicked()
            {
                actions.push(CrashAction::CopyAndContinue);
            }
            if components::button(ui, tokens, "Continue", ButtonKind::Secondary, true).clicked() {
                actions.push(CrashAction::Continue);
            }
        });
    }
    actions
}

/// Actions emitted by the splash screen (F353).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplashAction {
    /// Reconnect/reload after a load failure.
    Refresh,
}

/// Actions emitted by the offline screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineAction {
    /// Retry the failed request.
    Retry,
    /// Open the settings window (e.g. to adjust network-dependent integrations).
    OpenSettings,
}

/// Renders a compact, non-blocking offline notice above cached page content.
pub(crate) fn offline_banner(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &OfflineView,
) -> Vec<OfflineAction> {
    let mut actions = Vec::new();
    let bg = tokens.surface.to_color32();
    egui::Frame::new()
        .fill(bg)
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                components::draw_icon(
                    ui.painter(),
                    icon_rect,
                    Icon::Wifi,
                    components::muted_on(tokens, bg),
                );
                let slash = [
                    icon_rect.center() + Vec2::new(-8.0, -8.0),
                    icon_rect.center() + Vec2::new(8.0, 8.0),
                ];
                ui.painter()
                    .line_segment(slash, Stroke::new(1.8, components::danger_on(tokens, bg)));
                ui.add_space(2.0);
                let buttons_w = components::button_width(ui, "Retry")
                    + components::button_width(ui, "Open settings")
                    + 20.0;
                let text_width = (ui.available_width() - buttons_w).max(140.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(text_width, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new(&view.title)
                                .size(14.5)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::SemiBold,
                                ))
                                .color(tokens.text.to_color32()),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&view.message)
                                    .size(13.0)
                                    .color(components::muted_on(tokens, bg)),
                            )
                            .wrap(),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if components::button(ui, tokens, "Open settings", ButtonKind::Secondary, true)
                        .clicked()
                    {
                        actions.push(OfflineAction::OpenSettings);
                    }
                    if components::button(ui, tokens, "Retry", ButtonKind::Primary, true).clicked()
                    {
                        actions.push(OfflineAction::Retry);
                    }
                });
            });
        });
    actions
}

/// Renders a non-blocking banner when the player host is unavailable.
///
/// The rest of the application (navigation, Settings, sign-in, log access and
/// closing) stays interactive; only the playback area shows the failure reason
/// and an explicit retry. Returns `true` when "Try again" was activated.
pub(crate) fn playback_unavailable_banner(ui: &mut Ui, tokens: &ThemeTokens, reason: &str) -> bool {
    let mut retry = false;
    let bg = tokens.surface.to_color32();
    egui::Frame::new()
        .fill(bg)
        .stroke(crate::widgets::paint::edge(tokens))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                components::draw_icon(
                    ui.painter(),
                    icon_rect,
                    Icon::Warning,
                    components::danger_on(tokens, bg),
                );
                ui.add_space(2.0);
                let button_w = components::button_width(ui, "Try again");
                let text_width = (ui.available_width() - button_w - 16.0).max(140.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(text_width, 0.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new("Playback unavailable")
                                .size(14.5)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::SemiBold,
                                ))
                                .color(tokens.text.to_color32()),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(reason)
                                    .size(13.0)
                                    .color(components::muted_on(tokens, bg)),
                            )
                            .wrap(),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if components::button(ui, tokens, "Try again", ButtonKind::Primary, true)
                        .clicked()
                    {
                        retry = true;
                    }
                });
            });
        });
    retry
}

/// Renders the centered offline content into the available `ui` area.
pub(crate) fn offline_content(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &OfflineView,
) -> Vec<OfflineAction> {
    components::install_system_fallback_fonts(ui.ctx());
    let mut actions = Vec::new();
    let bg = tokens.background.to_color32();
    ui.allocate_ui_with_layout(ui.available_size(), Layout::top_down(Align::Center), |ui| {
        let mut content_height = 300.0;
        let available_height = ui.available_height();
        if available_height > content_height {
            ui.add_space((available_height - content_height) / 2.0);
        } else {
            content_height = available_height;
        }
        let _ = content_height;
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(64.0), Sense::hover());
        let circle = Rect::from_center_size(icon_rect.center(), Vec2::splat(56.0));
        ui.painter().circle_filled(circle.center(), 28.0, tokens.surface_alt.to_color32());
        components::draw_icon(
            ui.painter(),
            Rect::from_center_size(icon_rect.center(), Vec2::splat(34.0)),
            Icon::Wifi,
            components::muted_on(tokens, tokens.surface_alt.to_color32()),
        );
        let slash = [
            icon_rect.center() + Vec2::new(-20.0, -20.0),
            icon_rect.center() + Vec2::new(20.0, 20.0),
        ];
        ui.painter().line_segment(slash, Stroke::new(3.0, components::danger_on(tokens, bg)));
        ui.add_space(12.0);
        ui.label(
            RichText::new(&view.title)
                .size(24.0)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .color(tokens.text.to_color32()),
        );
        ui.add_space(6.0);
        ui.allocate_ui_with_layout(Vec2::new(360.0, 0.0), Layout::top_down(Align::Center), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(&view.message).size(14.5).color(components::muted_on(tokens, bg)),
                )
                .wrap(),
            );
        });
        if view.cached_content_available {
            ui.add_space(8.0);
            components::badge(
                ui,
                tokens,
                "Cached content remains available",
                tokens.success.to_color32(),
            );
        }
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            let retry_w = components::button_width(ui, "Retry");
            let settings_w = components::button_width(ui, "Open settings");
            let total = retry_w + settings_w + ui.spacing().item_spacing.x;
            ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
            if components::button(ui, tokens, "Retry", ButtonKind::Primary, true).clicked() {
                actions.push(OfflineAction::Retry);
            }
            if components::button(ui, tokens, "Open settings", ButtonKind::Secondary, true)
                .clicked()
            {
                actions.push(OfflineAction::OpenSettings);
            }
        });
    });
    actions
}

/// Renders the standalone offline screen window into `ui`.
pub fn show_offline(ui: &mut Ui, tokens: &ThemeTokens, view: &OfflineView) -> Vec<OfflineAction> {
    components::fill_background(ui, tokens);
    offline_content(ui, tokens, view)
}

/// Renders the loading splash (logo + 8-bar loader + status text) used before the
/// player host reports status (spec §26.2, F351–F356).
pub fn show_splash(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    status: &str,
    slow: bool,
    error: Option<&str>,
) -> Vec<SplashAction> {
    let mut actions = Vec::new();
    components::install_system_fallback_fonts(ui.ctx());
    components::fill_background(ui, tokens);
    let bg = tokens.background.to_color32();
    ui.allocate_ui_with_layout(ui.available_size(), Layout::top_down(Align::Center), |ui| {
        ui.add_space(90.0);
        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(160.0), Sense::hover());
        let center = logo_rect.center();
        crate::widgets::paint::gradient_circle(
            ui.painter(),
            center,
            68.0,
            crate::widgets::paint::fill_stops(tokens),
        );
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                center + Vec2::new(-15.0, -26.0),
                center + Vec2::new(-15.0, 26.0),
                center + Vec2::new(30.0, 0.0),
            ],
            tokens.on_accent().to_color32(),
            Stroke::NONE,
        ));
        ui.add_space(20.0);
        let (loader_rect, _) = ui.allocate_exact_size(Vec2::new(260.0, 130.0), Sense::hover());
        let heights = [10.0f32, 34.0, 64.0, 92.0, 92.0, 64.0, 34.0, 10.0];
        let bar_w = 12.0;
        let gap = 16.0;
        let total = heights.len() as f32 * bar_w + (heights.len() as f32 - 1.0) * gap;
        let start_x = loader_rect.center().x - total / 2.0;
        for (i, h) in heights.iter().enumerate() {
            let x = start_x + i as f32 * (bar_w + gap);
            let rect = Rect::from_min_max(
                Pos2::new(x, loader_rect.center().y - h / 2.0),
                Pos2::new(x + bar_w, loader_rect.center().y + h / 2.0),
            );
            ui.painter().rect_filled(rect, CornerRadius::same(6), tokens.text.to_color32());
        }
        ui.add_space(4.0);
        if let Some(error) = error {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Failed to load YouTube Music: {error}"))
                        .size(15.0)
                        .color(components::danger_on(tokens, bg)),
                )
                .wrap(),
            );
            ui.add_space(8.0);
            if components::button(ui, tokens, "Refresh YouTube Music", ButtonKind::Secondary, true)
                .clicked()
            {
                actions.push(SplashAction::Refresh);
            }
        } else {
            ui.label(RichText::new(status).size(15.0).color(components::muted_on(tokens, bg)));
            if slow {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("YouTube Music is taking longer than usual to load")
                        .size(14.0)
                        .color(components::danger_on(tokens, bg)),
                );
            }
        }
    });
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splash_load_error_refresh_button_emits_refresh() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tokens = ThemeTokens::dark();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let run = |time: f64, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                actions = show_splash(ui, &tokens, "", false, Some("network down"));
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
            (actions, nodes)
        };
        let (_, nodes) = run(0.0, Vec::new());
        let rect = nodes
            .iter()
            .find(|(label, _)| label.contains("Refresh YouTube Music"))
            .map(|(_, rect)| *rect)
            .expect("refresh button node");
        let pos = rect.center();
        let _ = run(
            0.01,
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
        let (actions, _) = run(
            0.02,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert!(actions.contains(&SplashAction::Refresh), "actions were {actions:?}");
    }
}
