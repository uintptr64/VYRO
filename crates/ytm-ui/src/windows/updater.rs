//! The Updater splash window (spec §26.5): 256×320, logo, 8-bar loader and status text.

use egui::{Align, CornerRadius, Layout, Pos2, Rect, RichText, Sense, Ui, Vec2};

use super::components;
use super::model::UpdateWindowView;
use crate::theme::ThemeTokens;

/// Renders the updater splash window into `ui`.
///
/// The bars are a deterministic static snapshot of the original loader (no repaint loop
/// is started from the UI; the app drives frames while a check is in flight).
pub fn show_updater(ui: &mut Ui, tokens: &ThemeTokens, view: &UpdateWindowView) {
    components::install_system_fallback_fonts(ui.ctx());
    components::fill_background(ui, tokens);
    let bg = tokens.background.to_color32();
    ui.allocate_ui_with_layout(ui.available_size(), Layout::top_down(Align::Center), |ui| {
        ui.add_space(18.0);
        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(128.0), Sense::hover());
        let center = logo_rect.center();
        crate::widgets::paint::gradient_circle(
            ui.painter(),
            center,
            54.0,
            crate::widgets::paint::fill_stops(tokens),
        );
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                center + Vec2::new(-12.0, -21.0),
                center + Vec2::new(-12.0, 21.0),
                center + Vec2::new(24.0, 0.0),
            ],
            tokens.on_accent().to_color32(),
            egui::Stroke::NONE,
        ));
        ui.add_space(12.0);
        let (loader_rect, _) = ui.allocate_exact_size(Vec2::new(180.0, 76.0), Sense::hover());
        let heights = [6.0f32, 20.0, 40.0, 54.0, 54.0, 40.0, 20.0, 6.0];
        let bar_w = 6.0;
        let gap = 8.0;
        let total = heights.len() as f32 * bar_w + (heights.len() as f32 - 1.0) * gap;
        let start_x = loader_rect.center().x - total / 2.0;
        let base_y = loader_rect.center().y;
        for (i, h) in heights.iter().enumerate() {
            let x = start_x + i as f32 * (bar_w + gap);
            let rect = Rect::from_min_max(
                Pos2::new(x, base_y - h / 2.0),
                Pos2::new(x + bar_w, base_y + h / 2.0),
            );
            ui.painter().rect_filled(rect, CornerRadius::same(3), tokens.text.to_color32());
        }
        ui.add_space(10.0);
        let muted = components::muted_on(tokens, bg);
        match view {
            UpdateWindowView::NotConfigured(reason) => {
                centered_wrapped(
                    ui,
                    220.0,
                    "Automatic updates aren't available",
                    13.0,
                    true,
                    tokens.text.to_color32(),
                );
                ui.add_space(4.0);
                let lower = reason.to_ascii_lowercase();
                let detail = if reason.trim().is_empty() || lower.contains("not configured") {
                    "Updates are not set up for this build.".to_string()
                } else if lower.contains("packaged") {
                    "Updates aren't available for this copy of the app.".to_string()
                } else if lower.contains("platform") {
                    "Automatic updates aren't available on this platform.".to_string()
                } else {
                    "Automatic updates aren't available for this build.".to_string()
                };
                centered_wrapped(ui, 220.0, &detail, 13.0, false, muted);
            }
            UpdateWindowView::Error => {
                centered_wrapped(
                    ui,
                    220.0,
                    "Couldn't check for updates",
                    13.0,
                    true,
                    components::danger_on(tokens, bg),
                );
                ui.add_space(4.0);
                centered_wrapped(
                    ui,
                    220.0,
                    "Check your internet connection, then try again later.",
                    11.0,
                    false,
                    muted,
                );
            }
            other => {
                centered_wrapped(ui, 230.0, &other.status_text(), 14.5, false, muted);
            }
        }
    });
}

fn centered_wrapped(
    ui: &mut Ui,
    width: f32,
    text: &str,
    size: f32,
    strong: bool,
    color: egui::Color32,
) {
    ui.allocate_ui_with_layout(Vec2::new(width, 0.0), Layout::top_down(Align::Center), |ui| {
        let mut rich = RichText::new(text).size(size).color(color);
        if strong {
            let bold = crate::widgets::fonts::Weight::SemiBold;
            rich = rich.family(crate::widgets::fonts::face(ui.ctx(), bold));
        }
        ui.add(egui::Label::new(rich).wrap());
    });
}
