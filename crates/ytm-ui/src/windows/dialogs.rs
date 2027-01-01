//! Modal dialogs and auxiliary request windows: companion authorization, custom CSS
//! picker, the old-app import question and the integration-error dialog.

use egui::{Align, Layout, RichText, ScrollArea, Sense, Ui, Vec2};

use super::components::{self, ButtonKind, Icon};
use super::model::*;
use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;

/// Room between a dialog's frame and its content.
fn padded<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new().inner_margin(12.0).show(ui, add).inner
}

/// Result of the companion authorization window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizeAction {
    /// The user pressed Allow.
    Allow,
    /// The user pressed Deny (or Escape). A closed window or a timeout must also be
    /// resolved as a denial by the app.
    Deny,
}

/// Renders the companion authorization request dialog (spec §26.7).
///
/// The app name is sanitized before painting; closing the dialog or letting the 30 s
/// timeout lapse is a denial and must be handled as [`AuthorizeAction::Deny`] by the app.
pub fn show_authorize(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AuthorizeRequestView,
) -> Vec<AuthorizeAction> {
    padded(ui, |ui| authorize_body(ui, tokens, view))
}

fn authorize_body(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AuthorizeRequestView,
) -> Vec<AuthorizeAction> {
    components::install_system_fallback_fonts(ui.ctx());
    let mut actions = Vec::new();
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        actions.push(AuthorizeAction::Deny);
    }
    let app_name = view.display_name();
    crate::widgets::fonts::ensure_system_fallback_for_texts(ui.ctx(), [app_name.as_ref()]);
    let bg = tokens.surface.to_color32();
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("An app wants access")
                    .size(22.0)
                    .family(crate::widgets::fonts::face(
                        ui.ctx(),
                        crate::widgets::fonts::Weight::Bold,
                    ))
                    .color(tokens.text.to_color32()),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let close = components::icon_button(
                    ui,
                    tokens,
                    Icon::Close,
                    "Close",
                    Vec2::new(28.0, 28.0),
                    true,
                );
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "window.An app wants access.close",
                    close.rect,
                    close.has_focus()
                );
                if close.clicked() {
                    actions.push(AuthorizeAction::Deny);
                }
            });
        });
        ui.add_space(12.0);
        ui.vertical_centered(|ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Let {app_name} control VYRO?"))
                        .size(17.5)
                        .color(tokens.text.to_color32()),
                )
                .wrap(),
            );
            ui.add_space(10.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Allow it only if {app_name} shows this same code."))
                        .size(15.0)
                        .color(tokens.text.to_color32()),
                )
                .wrap(),
            );
            ui.add_space(10.0);
            let code_color = components::ensure_contrast(tokens.accent.to_color32(), bg, tokens);
            ui.label(
                RichText::new(&view.code)
                    .size(34.0)
                    .family(crate::widgets::fonts::face(
                        ui.ctx(),
                        crate::widgets::fonts::Weight::Bold,
                    ))
                    .monospace()
                    .color(code_color),
            );
            if let Some(seconds) = view.seconds_remaining {
                ui.add_space(4.0);
                let unit = if seconds == 1 { "second" } else { "seconds" };
                ui.label(
                    RichText::new(format!("Says no by itself in {seconds} {unit}"))
                        .size(13.0)
                        .color(components::muted_on(tokens, bg)),
                );
            }
            ui.add_space(18.0);
            ui.allocate_ui_with_layout(
                Vec2::new(132.0, 36.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    let deny = components::button(ui, tokens, "Deny", ButtonKind::Danger, true);
                    crate::probe_record!(
                        ui.ctx(),
                        "main",
                        "dialog.authorize.deny",
                        deny.rect,
                        deny.has_focus()
                    );
                    if ui.memory(|m| m.focused().is_none()) {
                        deny.request_focus();
                    }
                    if deny.clicked() {
                        actions.push(AuthorizeAction::Deny);
                    }
                    ui.add_space(12.0);
                    let allow = components::button(ui, tokens, "Allow", ButtonKind::Ghost, true);
                    crate::probe_record!(
                        ui.ctx(),
                        "main",
                        "dialog.authorize.allow",
                        allow.rect,
                        allow.has_focus()
                    );
                    if allow.clicked() {
                        actions.push(AuthorizeAction::Allow);
                    }
                },
            );
        });
    });
    actions
}

/// What the user chose in the old-app import dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportAction {
    /// Copy the old settings.
    Migrate,
    /// Leave our settings as they are.
    Skip,
    /// Close a result dialog.
    Acknowledge,
}

/// Renders the one-time old-app import dialog.
pub fn show_import_dialog(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &ImportDialogView,
) -> Vec<ImportAction> {
    padded(ui, |ui| import_dialog_body(ui, tokens, view))
}

fn import_dialog_body(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &ImportDialogView,
) -> Vec<ImportAction> {
    components::install_system_fallback_fonts(ui.ctx());
    let mut actions = Vec::new();
    let bg = tokens.surface.to_color32();
    let icon = match &view.kind {
        ImportDialogKind::Ask => Icon::Info,
        ImportDialogKind::Success => Icon::Check,
        ImportDialogKind::Failed { .. } => Icon::Warning,
    };
    let (title, title_color) = match &view.kind {
        ImportDialogKind::Ask => ("Copy settings from the old app?", tokens.text.to_color32()),
        ImportDialogKind::Success => ("Settings copied", tokens.text.to_color32()),
        ImportDialogKind::Failed { .. } => {
            ("Settings not copied", components::danger_on(tokens, bg))
        }
    };
    ui.horizontal(|ui| {
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::hover());
        components::draw_icon(ui.painter(), icon_rect, icon, title_color);
        ui.label(
            RichText::new(title)
                .size(20.0)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .color(title_color),
        );
    });
    ui.add_space(8.0);
    match &view.kind {
        ImportDialogKind::Ask => {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "VYRO found a settings file from the old YouTube Music Desktop app (v1). It can copy the choices below. Nothing in the old app is changed.",
                    )
                    .size(14.0)
                    .color(tokens.text.to_color32()),
                )
                .wrap(),
            );
            if !view.preview_keys.is_empty() {
                ui.add_space(8.0);
                let names: Vec<String> =
                    view.preview_keys.iter().map(|key| friendly_setting_key(key)).collect();
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Found: {}", names.join(", ")))
                            .size(13.0)
                            .color(components::muted_on(tokens, bg)),
                    )
                    .wrap(),
                );
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let skip = components::button(ui, tokens, "Skip", ButtonKind::Secondary, true);
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "dialog.import.skip",
                    skip.rect,
                    skip.has_focus()
                );
                if skip.clicked() {
                    actions.push(ImportAction::Skip);
                }
                let migrate =
                    components::button(ui, tokens, "Copy settings", ButtonKind::Primary, true);
                crate::probe_record!(
                    ui.ctx(),
                    "main",
                    "dialog.import.migrate",
                    migrate.rect,
                    migrate.has_focus()
                );
                if migrate.clicked() {
                    actions.push(ImportAction::Migrate);
                }
            });
        }
        ImportDialogKind::Success => {
            ui.label(
                RichText::new("Your choices from the old app are now part of VYRO.")
                    .size(14.5)
                    .color(tokens.text.to_color32()),
            );
            ui.add_space(16.0);
            let close = components::button(ui, tokens, "Done", ButtonKind::Primary, true);
            crate::probe_record!(
                ui.ctx(),
                "main",
                "dialog.import.close",
                close.rect,
                close.has_focus()
            );
            if close.clicked() {
                actions.push(ImportAction::Acknowledge);
            }
        }
        ImportDialogKind::Failed { detail } => {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "The copy stopped before it finished. Your current settings were left as they were.",
                    )
                    .size(14.5)
                    .color(tokens.text.to_color32()),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(display_text(&friendly_import_detail(detail)).into_owned())
                        .size(13.5)
                        .color(components::danger_on(tokens, bg)),
                )
                .wrap(),
            );
            ui.add_space(16.0);
            let close = components::button(ui, tokens, "Dismiss", ButtonKind::Primary, true);
            crate::probe_record!(
                ui.ctx(),
                "main",
                "dialog.import.close",
                close.rect,
                close.has_focus()
            );
            if close.clicked() {
                actions.push(ImportAction::Acknowledge);
            }
        }
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        if matches!(view.kind, ImportDialogKind::Ask) {
            actions.push(ImportAction::Skip);
        } else {
            actions.push(ImportAction::Acknowledge);
        }
    }
    actions
}

/// Result of the integration error dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrationErrorAction {
    /// Dismiss the dialog.
    Acknowledge,
}

/// Renders the "Integration Error" dialog (F023).
pub fn show_integration_error(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &IntegrationErrorView,
) -> Vec<IntegrationErrorAction> {
    padded(ui, |ui| integration_error_body(ui, tokens, view))
}

fn integration_error_body(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &IntegrationErrorView,
) -> Vec<IntegrationErrorAction> {
    components::install_system_fallback_fonts(ui.ctx());
    let mut actions = Vec::new();
    let bg = tokens.surface.to_color32();
    let name = friendly_integration_name(&view.integration);
    ui.horizontal(|ui| {
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::hover());
        components::draw_icon(
            ui.painter(),
            icon_rect,
            Icon::Warning,
            components::warning_on(tokens, bg),
        );
        ui.label(
            RichText::new(display_text(&format!("{name} didn't start")).into_owned())
                .size(20.0)
                .family(crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Bold))
                .color(tokens.text.to_color32()),
        );
    });
    ui.add_space(8.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Everything else keeps working. Sort out the problem below, then switch it on again in Settings.",
            )
            .size(14.0)
            .color(tokens.text.to_color32()),
        )
        .wrap(),
    );
    ui.add_space(8.0);
    ScrollArea::vertical()
        .id_salt("integration-error")
        .max_height(160.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        display_text(&friendly_integration_detail(&view.detail)).into_owned(),
                    )
                    .size(13.5)
                    .color(components::muted_on(tokens, bg)),
                )
                .wrap(),
            );
        });
    ui.add_space(12.0);
    let close = components::button(ui, tokens, "Dismiss", ButtonKind::Primary, true);
    crate::probe_record!(
        ui.ctx(),
        "main",
        "dialog.integration.close",
        close.rect,
        close.has_focus()
    );
    if close.clicked() {
        actions.push(IntegrationErrorAction::Acknowledge);
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::Enter)) {
        actions.push(IntegrationErrorAction::Acknowledge);
    }
    actions
}

fn friendly_setting_key(key: &str) -> String {
    match key.trim() {
        "settings-companion-server" => "Remote control".into(),
        "settings-continue-where-left-of" => "Bring back my last song".into(),
        "settings-custom-css-page" => "Custom CSS".into(),
        "settings-page-zoom" => "Zoom".into(),
        "settings-accelerators.media-play-pause" => "Play/pause shortcut".into(),
        other => {
            let cleaned = other.trim_start_matches("settings-").replace(['-', '_', '.'], " ");
            let mut words = cleaned.split_whitespace();
            match words.next() {
                Some(first) => {
                    let mut out = format!(
                        "{}{}",
                        first
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_default(),
                        first.chars().skip(1).collect::<String>()
                    );
                    for word in words {
                        out.push(' ');
                        out.push_str(word);
                    }
                    out
                }
                None => "Setting".into(),
            }
        }
    }
}

fn friendly_import_detail(detail: &str) -> String {
    let detail = detail.trim();
    if let Some((key, rest)) = detail.split_once(':') {
        let key_name = friendly_setting_key(key);
        let message = rest
            .trim()
            .replace("expected an integer in 30..=300", "should be a whole number from 30 to 300")
            .replace("expected an integer in 0..=2", "should be a whole number from 0 to 2")
            .replace("expected an integer in 220..=480", "should be a whole number from 220 to 480")
            .replace("expected an integer in 1..=12", "should be a whole number from 1 to 12");
        if !key_name.is_empty() && !message.is_empty() {
            return format!("{key_name}: {message}");
        }
    }
    if detail.is_empty() {
        "Nothing more is known about the problem.".into()
    } else {
        detail.to_string()
    }
}

fn friendly_integration_name(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "companion server" => "Remote control".into(),
        "discord rich presence" => "Discord status".into(),
        "enhanced media service" => "System media controls".into(),
        "" => "An integration".into(),
        _ => name.trim().to_string(),
    }
}

fn friendly_integration_detail(detail: &str) -> String {
    let mut cleaned: Vec<&str> = Vec::new();
    for line in detail.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("at ") && (trimmed.contains(".rs:") || trimmed.contains("/src/")) {
            continue;
        }
        let trimmed = trimmed.strip_prefix("Error: ").unwrap_or(trimmed);
        if !trimmed.is_empty() {
            cleaned.push(trimmed);
        }
    }
    let joined = cleaned.join(" ");
    let lower = joined.to_ascii_lowercase();
    if lower.contains("address already in use") || lower.contains("os error 98") {
        "Another app is already using the companion server. Close it, then try again in Settings."
            .into()
    } else if lower.contains("permission denied") || lower.contains("os error 13") {
        "Permission denied. Check your firewall or system settings, then try again in Settings."
            .into()
    } else if joined.is_empty() {
        "No further details were provided.".into()
    } else {
        "Something went wrong while starting it. Check Settings and try again.".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_denies_authorization_and_allow_button_is_available() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = AuthorizeRequestView {
            request_id: "r1".into(),
            app_name: "Test".into(),
            code: "0000".into(),
            seconds_remaining: Some(30),
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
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
            actions = show_authorize(ui, &tokens, &view);
        });
        out.textures_delta.clear();
        assert!(actions.contains(&AuthorizeAction::Deny));
    }

    #[test]
    fn authorize_window_close_button_denies() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = AuthorizeRequestView {
            request_id: "r-close".into(),
            app_name: "Test".into(),
            code: "0000".into(),
            seconds_remaining: None,
        };
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let run = |time: f64, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut actions = Vec::new();
            let mut out = ctx.run_ui(input, |ui| {
                actions = show_authorize(ui, &tokens, &view);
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
        let close_rect = nodes
            .iter()
            .find(|(label, _)| *label == "Close")
            .map(|(_, rect)| *rect)
            .expect("close button node");
        let pos = close_rect.center();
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
        assert!(actions.contains(&AuthorizeAction::Deny), "actions were {actions:?}");
    }

    #[test]
    fn authorization_request_view_sanitizes_untrusted_name() {
        let view = AuthorizeRequestView {
            request_id: "r1".into(),
            app_name: "\u{202E}Bad\u{0007}App".into(),
            code: "0427".into(),
            seconds_remaining: Some(30),
        };
        assert_eq!(view.display_name(), "BadApp");
    }
}
