//! Settings > Playback > Recommendations.

use egui::{Id, RichText, Ui};

use super::components::{self, ButtonKind};
use super::model::SettingsView;
use super::settings::{RowOptions, SettingsAction, setting_row};
use crate::theme::ThemeTokens;

/// The line that says where the learning data is.
pub const LOCAL_NOTE: &str = "What is learned stays on this PC and is never sent anywhere.";

/// Draws the section: one card.
pub(crate) fn recommendations_section(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &SettingsView,
    actions: &mut Vec<SettingsAction>,
) {
    components::group(ui, tokens, Some("Recommendations"), |ui| {
        let mut autoplay = view.autoplay_recommendations;
        let title = "Fill the queue with recommendations";
        let options = RowOptions::new(title)
            .description("Adds songs when little is left to play, and keeps playing recommendations when the queue runs out.");
        setting_row(ui, tokens, options, 52.0, |ui| {
            if components::toggle(ui, tokens, &mut autoplay, true, title) {
                actions.push(SettingsAction::SetBool {
                    key: "playback.autoplayRecommendations",
                    value: autoplay,
                });
            }
        });
        let mut learn = view.recommendations_enabled;
        let title = "Learn from what you play";
        let options = RowOptions::new(title).description(LOCAL_NOTE);
        setting_row(ui, tokens, options, 52.0, |ui| {
            if components::toggle(ui, tokens, &mut learn, true, title) {
                actions
                    .push(SettingsAction::SetBool { key: "recommendations.enabled", value: learn });
            }
        });
        reset_row(ui, tokens, actions);
        ui.add_space(6.0);
    });
}

fn reset_row(ui: &mut Ui, tokens: &ThemeTokens, actions: &mut Vec<SettingsAction>) {
    let id = Id::unique("settings.recommendations.confirm-reset");
    let asking = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
    if !asking {
        let reset = "Reset recommendations";
        if components::button(ui, tokens, reset, ButtonKind::Secondary, true).clicked() {
            ui.data_mut(|data| data.insert_temp(id, true));
        }
        return;
    }
    ui.add(
        egui::Label::new(
            RichText::new(
                "Forget everything that was learned and show hidden Home shelves and cards again? This can't be undone.",
            )
            .size(13.5)
            .color(components::muted_on(tokens, tokens.background.to_color32())),
        )
        .wrap(),
    );
    ui.horizontal(|ui| {
        if components::button(ui, tokens, "Reset", ButtonKind::Primary, true).clicked() {
            actions.push(SettingsAction::ResetRecommendations);
            ui.data_mut(|data| data.remove::<bool>(id));
        }
        if components::button(ui, tokens, "Cancel", ButtonKind::Secondary, true).clicked() {
            ui.data_mut(|data| data.remove::<bool>(id));
        }
    });
}
