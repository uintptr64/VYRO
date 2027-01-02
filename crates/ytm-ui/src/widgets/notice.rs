//! The one notice card: bottom centre, above the player bar. It floats, so the
//! page never moves, and it never takes the keyboard focus.

use std::time::Instant;

use egui::{Align2, CornerRadius, Id, Rect, RichText, Sense, Vec2};

use super::motion;
use crate::action::UiAction;
use crate::notice::Button;
use crate::notice::{Mark, Notice};
use crate::theme::{RADIUS_PANEL, ThemeTokens};
use crate::view_model::ViewModel;
use crate::windows::components::{self, ButtonKind};
use crate::windows::settings::TOAST_STACK_ID;

/// The problems that are true right now.
fn states(vm: &ViewModel, unresponsive: bool) -> Vec<Notice> {
    let mut states = Vec::new();
    if vm.account == ytm_api::AccountState::Expired {
        states.push(Notice::SignInExpired);
    }
    if vm.confirm_sign_in {
        states.push(Notice::ConfirmSignIn);
    }
    if matches!(vm.account, ytm_api::AccountState::SignedIn(_))
        && (vm.account_unconfirmed || vm.account_context_invalid)
    {
        states.push(Notice::AccountUnconfirmed);
    }
    if unresponsive {
        states.push(Notice::Unresponsive);
    }
    states
}

/// Draws the card, if there is one, `above` points from the window's bottom.
/// Returns what its button or closing asks for.
pub fn show(
    ctx: &egui::Context,
    tokens: &ThemeTokens,
    vm: &mut ViewModel,
    unresponsive: bool,
    above: f32,
) -> Option<Button> {
    let now = Instant::now();
    let states = states(vm, unresponsive);
    let playing = vm.player.is_playing();
    let card = vm.notices.update(now, &states, playing);
    if let Some(at) = vm.notices.next_change(now) {
        ctx.request_repaint_after(at.saturating_duration_since(now));
    }
    let stack = Id::unique(TOAST_STACK_ID);
    let Some(card) = card else {
        ctx.data_mut(|data| data.remove::<Rect>(stack));
        return None;
    };
    let text = card.text();
    super::fonts::ensure_system_fallback_for_texts(ctx, [text.as_str()]);
    let fade = motion::appear(ctx, Id::unique("ytm-notice-in").with(&text), motion::POP);
    let (mut asked, mut close) = (None, false);
    let shown = egui::Area::new(Id::unique("ytm-notice"))
        // Above dialogs, so it stays readable.
        .order(egui::Order::Tooltip)
        .anchor(Align2::CENTER_BOTTOM, [0.0, -(above + 12.0)])
        .show(ctx, |ui| {
            ui.multiply_opacity(fade);
            let fill = tokens.surface.to_color32();
            egui::Frame::new()
                .fill(fill)
                .corner_radius(CornerRadius::same(RADIUS_PANEL))
                .shadow(ui.visuals().popup_shadow)
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let (mark, _) =
                            ui.allocate_exact_size(Vec2::new(16.0, 26.0), Sense::hover());
                        let (icon, color) = match card.notice.mark() {
                            Mark::Done => (components::Icon::Check, tokens.success.to_color32()),
                            Mark::Warning => {
                                (components::Icon::Warning, tokens.warning.to_color32())
                            }
                        };
                        let mark = Rect::from_center_size(mark.center(), Vec2::splat(16.0));
                        components::draw_icon(ui.painter(), mark, icon, color);
                        let label = ui.add(
                            egui::Label::new(
                                RichText::new(super::bidi::display_text(&text).as_ref())
                                    .size(14.0)
                                    .color(tokens.text.to_color32()),
                            )
                            .selectable(false)
                            .truncate(),
                        );
                        ui.ctx().accesskit_node_builder(label.id, |node| {
                            node.set_live(egui::accesskit::Live::Polite);
                        });
                        // For the end-to-end run, which reads what is shown.
                        let level = match card.notice.mark() {
                            Mark::Done => "Success",
                            Mark::Warning => "Error",
                        };
                        crate::probe_record!(
                            ui.ctx(),
                            "main",
                            &format!("toast.{level}.{text}"),
                            label.rect,
                            false
                        );
                        if let Some((name, action)) = card.notice.action() {
                            let button =
                                components::button(ui, tokens, name, ButtonKind::Secondary, true);
                            crate::probe_record!(
                                ui.ctx(),
                                "main",
                                &format!("toast.{}", name.to_ascii_lowercase().replace(' ', "-")),
                                button.rect,
                                button.has_focus()
                            );
                            if button.clicked() {
                                asked = Some(action);
                                close = card.notice.kind() == crate::notice::Kind::Quiet;
                            }
                        }
                    });
                });
        });
    let rect = shown.response.rect;
    let (pointer, clicked, escape) = ctx.input(|input| {
        (
            input.pointer.hover_pos(),
            input.pointer.primary_clicked(),
            input.key_pressed(egui::Key::Escape),
        )
    });
    let over = pointer.is_some_and(|at| rect.contains(at));
    vm.notices.hold(over, now);
    // Escape belongs to a dialog or a text field first.
    let escape = escape
        && ctx.memory(|memory| memory.focused().is_none() && memory.top_modal_layer().is_none());
    if asked.is_none() && (escape || (over && clicked)) {
        close = true;
        if card.notice == Notice::ConfirmSignIn {
            asked = Some(Button::Ui(UiAction::DismissSignInConfirmation));
        }
    }
    if close {
        vm.notices.close(now);
        ctx.request_repaint();
    }
    // The settings panel is laid out clear of this, so redraw once it changes.
    if ctx.data(|data| data.get_temp::<Rect>(stack)) != Some(rect) {
        ctx.data_mut(|data| data.insert_temp(stack, rect));
        ctx.request_repaint();
    }
    asked
}
