//! What the window shows while the app is not ready yet: the icon, a slim bar
//! with the real share done, and the steps in plain words.
//!
//! It is drawn from the first frame, so a typical fast start still shows real
//! progress instead of hiding it; it stays at least [`MIN_VISIBLE`] seconds so
//! it never flashes, then fades. The bar only ever moves forward.

use std::time::Duration;

use egui::{
    Color32, Context, CornerRadius, FontId, Id, Painter, Rect, Role, Sense, Ui, Vec2, WidgetInfo,
    pos2, vec2,
};

use crate::theme::ThemeTokens;
use crate::view_model::{StartupStep, StartupStepState, StartupVm};
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::style::{muted_text, text_color};

/// Kept for callers that refer to the old hidden period: the screen now shows
/// from the first frame.
pub const DELAY: f64 = 0.0;
/// Seconds the screen stays before fading, even when start-up was instant.
pub const MIN_VISIBLE: f64 = 0.2;
/// Seconds of the fade once the app is ready.
pub const FADE: f64 = 0.15;
/// Time constant of the bar's glide, in seconds.
const GLIDE: f64 = 0.12;
const BAR: Vec2 = Vec2::new(260.0, 4.0);
const LINE: f32 = 20.0;

#[derive(Debug, Clone, Copy)]
struct Progress {
    since: f64,
    last: f64,
    shown: f32,
    target: f32,
    ready_at: Option<f64>,
}

/// What the loading screen wants of this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cover {
    /// Nothing: draw the app.
    None,
    /// Not ready: draw only [`paint`], the app is not there yet.
    Full {
        /// Whether the delay has passed and the screen itself shows.
        visible: bool,
    },
    /// Ready: draw the app and [`paint`] over it at this opacity.
    Fading(f32),
}

fn id() -> Id {
    Id::unique("startup-loading")
}

/// Advances the screen's clock. Call once a frame.
pub fn advance(ctx: &Context, startup: Option<&StartupVm>) -> Cover {
    let now = ctx.input(|input| input.time);
    let Some(startup) = startup else {
        ctx.data_mut(|data| data.remove::<Progress>(id()));
        return Cover::None;
    };
    let reduced = ctx.global_style().animation_time <= 0.0;
    let last = ctx.data(|data| data.get_temp::<Progress>(id()));
    if startup.ready && last.is_none() {
        // The screen already faded away; a later step update must not bring it back.
        ctx.data_mut(|data| data.remove::<Progress>(id()));
        return Cover::None;
    }
    let mut progress =
        last.unwrap_or(Progress { since: now, last: now, shown: 0.0, target: 0.0, ready_at: None });
    let real = if startup.fraction.is_finite() { startup.fraction.clamp(0.0, 1.0) } else { 0.0 };
    // Never behind the ticks below it.
    let finished = listed(startup)
        .filter(|step| !matches!(step.state, StartupStepState::Pending | StartupStepState::Running))
        .count();
    let real = real.max(finished as f32 / listed(startup).count().max(1) as f32);
    let elapsed = (now - progress.last).max(0.0);
    progress.last = now;
    progress.target = progress.target.max(real);
    if startup.ready {
        // A quick start still shows the screen long enough to read, never a flash.
        if progress.ready_at.is_none() && now - progress.since < MIN_VISIBLE {
            progress.shown = progress.target;
            ctx.data_mut(|data| data.insert_temp(id(), progress));
            ctx.request_repaint_after(Duration::from_secs_f64(
                (MIN_VISIBLE - (now - progress.since)).max(0.0),
            ));
            return Cover::Full { visible: true };
        }
        let at = *progress.ready_at.get_or_insert(now);
        let alpha = 1.0 - ((now - at) / FADE) as f32;
        if alpha <= 0.0 || reduced {
            ctx.data_mut(|data| data.remove::<Progress>(id()));
            return Cover::None;
        }
        progress.shown = progress.shown.max(progress.target);
        ctx.data_mut(|data| data.insert_temp(id(), progress));
        ctx.request_repaint();
        return Cover::Fading(alpha.min(1.0));
    }
    progress.ready_at = None;
    if reduced || crate::widgets::skeleton::immediate(ctx) {
        progress.shown = progress.target;
    } else {
        let step = 1.0 - (-elapsed.min(0.1) / GLIDE).exp();
        progress.shown += (progress.target - progress.shown) * step as f32;
        if progress.target - progress.shown > 0.002 {
            ctx.request_repaint();
        } else {
            progress.shown = progress.target;
        }
    }
    ctx.data_mut(|data| data.insert_temp(id(), progress));
    Cover::Full { visible: true }
}

/// The steps with a line: a skipped one loads nothing.
fn listed(startup: &StartupVm) -> impl Iterator<Item = &StartupStep> {
    startup.steps.iter().filter(|step| step.state != StartupStepState::Skipped)
}

fn running(steps: &[StartupStep]) -> Option<&StartupStep> {
    steps
        .iter()
        .find(|step| step.state == StartupStepState::Running)
        .or_else(|| steps.iter().find(|step| step.state == StartupStepState::Pending))
}

fn centred(painter: &Painter, x: f32, y: f32, text: &str, size: f32, color: Color32) -> Rect {
    painter.text(pos2(x, y), egui::Align2::CENTER_CENTER, text, FontId::proportional(size), color)
}

/// Paints the screen over `rect` at `opacity`, taking the pointer.
pub fn paint(ui: &mut Ui, tokens: &ThemeTokens, startup: &StartupVm, rect: Rect, opacity: f32) {
    let shown = ui.ctx().data(|data| data.get_temp::<Progress>(id())).map_or(0.0, |p| p.shown);
    ui.interact(rect, id().with("cover"), Sense::click_and_drag());
    let mut painter = ui.painter().with_clip_rect(rect);
    painter.multiply_opacity(opacity);
    painter.rect_filled(rect, CornerRadius::ZERO, Color32::BLACK);
    let background = Color32::BLACK;
    let muted = muted_text(tokens, background);

    let count = listed(startup).count() as f32;
    let height = 56.0 + 24.0 + BAR.y + 30.0 + 22.0 + count * LINE;
    // In a short window the list gives way first.
    let top = rect.top() + ((rect.height() - height) * 0.42).max(16.0);
    let x = rect.center().x;

    let logo = Rect::from_min_size(pos2(x - 28.0, top), Vec2::splat(56.0));
    crate::windows::components::draw_logo(&painter, logo);

    let width = BAR.x.min(rect.width() - 48.0);
    let track =
        Rect::from_min_size(pos2(x - width * 0.5, logo.bottom() + 24.0), vec2(width, BAR.y));
    let radius = CornerRadius::same(2);
    painter.rect_filled(track, radius, tokens.surface_raised.to_color32());
    if shown > 0.0 {
        let fill = Rect::from_min_size(track.min, vec2((width * shown).max(BAR.y), BAR.y));
        painter.rect_filled(fill, radius, tokens.accent_color());
    }
    let step = running(&startup.steps).map_or("Starting", |step| step.label);
    let label =
        centred(&painter, x, track.bottom() + 22.0, step, 15.0, text_color(tokens, background));
    let bar = ui.interact(track, id().with("bar"), Sense::hover());
    bar.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, step);
        info.value = Some(f64::from((shown * 100.0).round()));
        info
    });

    let mut y = label.bottom() + 24.0;
    let list_width = width.min(220.0);
    for (index, entry) in listed(startup).enumerate() {
        if y > rect.bottom() - 8.0 {
            break;
        }
        let (icon, color, note) = match entry.state {
            StartupStepState::Done => (Some(Icon::Check), muted, ""),
            StartupStepState::Failed => (Some(Icon::Warning), muted, " · couldn't load"),
            StartupStepState::Running => (None, text_color(tokens, background), ""),
            StartupStepState::Pending | StartupStepState::Skipped => {
                (None, muted.gamma_multiply(0.7), "")
            }
        };
        let mark = Rect::from_center_size(pos2(x - list_width * 0.5 + 6.0, y), Vec2::splat(12.0));
        match icon {
            Some(icon) => paint_icon(&painter, mark, icon, muted),
            None if entry.state == StartupStepState::Running => {
                painter.circle_filled(mark.center(), 3.0, tokens.accent_color());
            }
            None => {
                painter.circle_stroke(mark.center(), 3.0, egui::Stroke::new(1.0, color));
            }
        }
        let text = format!("{}{note}", entry.label);
        let line = painter.text(
            pos2(mark.right() + 10.0, y),
            egui::Align2::LEFT_CENTER,
            &text,
            FontId::proportional(13.0),
            color,
        );
        let response = ui.interact(line, id().with(("step", index)), Sense::hover());
        let state = match entry.state {
            StartupStepState::Done => "done",
            StartupStepState::Running => "loading",
            StartupStepState::Pending => "waiting",
            _ => "",
        };
        response.widget_info(|| {
            let spoken = if state.is_empty() { text.clone() } else { format!("{text}, {state}") };
            WidgetInfo::labeled(Role::Label, true, spoken)
        });
        y += LINE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view_model::{StartupStep, StartupStepState, StartupVm};
    use egui::{CentralPanel, Context, Pos2, RawInput, Rect, Vec2};

    fn startup(ready: bool) -> StartupVm {
        StartupVm {
            steps: vec![
                StartupStep { label: "Opening your settings", state: StartupStepState::Done },
                StartupStep { label: "Loading Home", state: StartupStepState::Done },
                StartupStep { label: "Warming up other tabs", state: StartupStepState::Running },
            ],
            fraction: 0.66,
            ready,
        }
    }

    fn frame(
        ctx: &Context,
        time: f64,
        startup: &StartupVm,
        paint_it: bool,
    ) -> (Cover, Vec<String>) {
        let input = RawInput {
            time: Some(time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))),
            ..Default::default()
        };
        let mut cover = Cover::None;
        let mut output = ctx.run_ui(input, |ui| {
            CentralPanel::default().show(ui, |ui| {
                cover = advance(ui.ctx(), Some(startup));
                if paint_it && !matches!(cover, Cover::None) {
                    let tokens = ThemeTokens::dark();
                    paint(ui, &tokens, startup, ui.max_rect(), 1.0);
                }
            });
        });
        output.textures_delta.clear();
        let labels = output
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        node.label().or_else(|| node.value()).map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        (cover, labels)
    }

    #[test]
    fn visible_from_the_first_frame_with_warm_up_steps_then_fades_after_a_short_hold() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let not_ready = startup(false);
        let (cover, labels) = frame(&ctx, 0.0, &not_ready, true);
        assert_eq!(cover, Cover::Full { visible: true });
        assert!(labels.iter().any(|label| label.contains("Warming up other tabs")), "{:?}", labels);

        let ready = startup(true);
        let (cover, _) = frame(&ctx, 0.05, &ready, true);
        assert_eq!(cover, Cover::Full { visible: true }, "fast start flashed away");
        let (cover, _) = frame(&ctx, MIN_VISIBLE + 0.01, &ready, true);
        assert!(matches!(cover, Cover::Fading(alpha) if alpha > 0.9), "{cover:?}");
        let (cover, _) = frame(&ctx, MIN_VISIBLE + FADE + 0.02, &ready, true);
        assert_eq!(cover, Cover::None);
        // A later progress event after the fade must not show the screen again.
        let (cover, labels) = frame(&ctx, MIN_VISIBLE + FADE + 1.0, &ready, true);
        assert_eq!(cover, Cover::None);
        assert!(labels.is_empty(), "app view was hidden again: {labels:?}");
    }
}
