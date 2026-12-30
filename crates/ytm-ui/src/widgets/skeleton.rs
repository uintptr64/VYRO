//! The one look for everything that is still loading: soft dark blocks in the
//! shape of the content, with a slow quiet pulse.
//!
//! Nothing is painted for the first [`DELAY`] seconds, so data that arrives at
//! once never flickers. Frames are asked for only while a block is on screen,
//! about fifteen a second; none when motion is reduced, "Low-power animation"
//! is on, or the window is minimised or hidden.

use std::f64::consts::TAU;
use std::time::Duration;

use egui::{
    Color32, Context, CornerRadius, FontId, Id, Painter, Rect, Role, Sense, Stroke, StrokeKind, Ui,
    Vec2, WidgetInfo, pos2, vec2,
};

use crate::theme::ThemeTokens;

/// Seconds before a skeleton is painted at all.
pub const DELAY: f64 = 0.08;
/// Seconds content takes to fade in over a skeleton that was shown.
pub const FADE: f64 = 0.15;
/// Seconds between two pictures of the pulse.
const STEP: f64 = 1.0 / 15.0;
/// Seconds after which a region that is still loading comes to rest: something
/// that never arrives must not keep the window drawing.
const REST_AFTER: f64 = 20.0;
/// Seconds of one pulse.
const PERIOD: f64 = 1.8;

#[derive(Debug, Clone, Copy)]
struct Episode {
    start: f64,
    frame: u64,
}

fn still_id() -> Id {
    Id::unique("skeleton-still")
}

fn immediate_id() -> Id {
    Id::unique("skeleton-immediate")
}

/// Holds the blocks still ("Low-power animation"). Call when the setting is
/// read; reduced motion is taken from the style by itself.
pub fn set_still(ctx: &Context, still: bool) {
    ctx.data_mut(|data| data.insert_temp(still_id(), still));
}

/// Paints skeletons from their first frame, at rest. For pictures and tests.
pub fn set_immediate(ctx: &Context) {
    ctx.data_mut(|data| data.insert_temp(immediate_id(), true));
}

pub(crate) fn immediate(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(immediate_id())) == Some(true)
}

/// The blocks of one loading region in this frame.
#[derive(Debug, Clone, Copy)]
pub struct Skeleton {
    color: Color32,
    /// Drawn in high contrast only, where the fill alone is too quiet.
    edge: Stroke,
    visible: bool,
    /// When a block that is on screen needs the next frame.
    wait: Option<Duration>,
}

impl Skeleton {
    /// Starts (or goes on with) the region `key`. Call once a frame where it is
    /// drawn, before its blocks; screen readers get one "Loading" for it.
    pub fn begin(ui: &mut Ui, tokens: &ThemeTokens, key: &str) -> Self {
        let region = ui.available_rect_before_wrap();
        let response = ui.interact(region, ui.scope_id().with(("skeleton", key)), Sense::hover());
        response.widget_info(|| WidgetInfo::labeled(Role::Label, true, "Loading"));
        Self::quiet(ui.ctx(), tokens, Id::unique(("skeleton", key)))
    }

    /// As [`Self::begin`] without the announcement, for a region that names
    /// itself.
    pub fn quiet(ctx: &Context, tokens: &ThemeTokens, key: Id) -> Self {
        let frame = ctx.cumulative_frame_nr();
        let (now, hidden) = ctx.input(|input| {
            let view = input.viewport();
            (input.time, view.minimized == Some(true) || view.visible() == Some(false))
        });
        let (immediate, low_power) = ctx.data(|data| {
            (
                data.get_temp::<bool>(immediate_id()) == Some(true),
                data.get_temp::<bool>(still_id()) == Some(true),
            )
        });
        let start = ctx.data_mut(|data| {
            let episode = data
                .get_temp::<Episode>(key)
                // A frame without it: the next loading starts afresh.
                .filter(|last| frame <= last.frame + 1)
                .map_or(now, |last| last.start);
            data.insert_temp(key, Episode { start: episode, frame });
            episode
        });
        let age = now - start;
        let visible = immediate || age >= DELAY;
        let still =
            immediate || low_power || age >= REST_AFTER || ctx.global_style().animation_time <= 0.0;
        let wait = if hidden {
            None
        } else if !visible {
            Some(Duration::from_secs_f64(DELAY - age))
        } else if !still {
            // egui takes a frame's length off the delay.
            let frame_time = f64::from(ctx.input(|input| input.predicted_dt));
            Some(Duration::from_secs_f64(STEP + frame_time))
        } else {
            None
        };
        let level = if still { 0.5 } else { 0.5 - 0.5 * (TAU * age / PERIOD).cos() as f32 };
        let color = tokens
            .surface_alt
            .to_color32()
            .lerp_to_gamma(tokens.surface_raised.to_color32(), level);
        Self { color, edge: super::paint::edge(tokens), visible, wait }
    }

    /// Paints a block.
    pub fn paint(&self, painter: &Painter, rect: Rect, radius: u8) {
        if !painter.clip_rect().intersects(rect) {
            return;
        }
        if let Some(wait) = self.wait {
            painter.ctx().request_repaint_after(wait);
        }
        if self.visible {
            painter.rect_filled(rect, CornerRadius::same(radius), self.color);
            if self.edge != Stroke::NONE {
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(radius),
                    self.edge,
                    StrokeKind::Inside,
                );
            }
        }
    }

    /// Takes `size` from the layout and paints a block there.
    pub fn block(&self, ui: &mut Ui, size: Vec2, radius: u8) -> Rect {
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        self.paint(ui.painter(), rect, radius);
        rect
    }

    /// Takes the room of one line of text of `size` points and paints a bar in
    /// it, so what follows sits where it will with the words there.
    pub fn line(&self, ui: &mut Ui, width: f32, size: f32) -> Rect {
        let row = ui.fonts_mut(|fonts| fonts.row_height(&FontId::proportional(size)));
        let width = width.min(ui.available_width()).max(0.0);
        let (rect, _) = ui.allocate_exact_size(vec2(width, row), Sense::hover());
        self.bar(ui.painter(), rect.left(), rect.center().y, width, size);
        rect
    }

    /// The bar that stands for text of `size` points centred on `y`.
    pub fn bar(&self, painter: &Painter, left: f32, y: f32, width: f32, size: f32) {
        let height = (size * 0.72).round();
        let rect = Rect::from_min_size(pos2(left, y - height * 0.5), vec2(width, height));
        self.paint(painter, rect, (height * 0.5).min(6.0) as u8);
    }
}

#[derive(Debug, Clone, Copy)]
struct Reveal {
    page: Id,
    /// The last frame that was loading, and when it began.
    loading: Option<(u64, f64)>,
    shown_at: Option<f64>,
}

/// Fades a page's content in when it replaces a skeleton that was on screen.
/// `loading` says whether this frame draws the skeleton.
pub fn reveal(ui: &mut Ui, page: Id, loading: bool) {
    let ctx = ui.ctx().clone();
    let id = Id::unique("skeleton-reveal");
    let now = ctx.input(|input| input.time);
    let frame = ctx.cumulative_frame_nr();
    let mut state = ctx
        .data(|data| data.get_temp::<Reveal>(id))
        // Another page starts clean: a kept one shows at once.
        .filter(|state| state.page == page)
        .unwrap_or(Reveal { page, loading: None, shown_at: None });
    if loading {
        let since =
            state.loading.filter(|(last, _)| frame <= last + 1).map_or(now, |(_, since)| since);
        state = Reveal { page, loading: Some((frame, since)), shown_at: None };
    } else if let Some((last, since)) = state.loading.take() {
        // Only when the blocks were really seen, on this page, just before.
        if frame <= last + 1 && now - since >= DELAY && ctx.global_style().animation_time > 0.0 {
            state.shown_at = Some(now);
        }
    }
    if let Some(at) = state.shown_at {
        let alpha = ((now - at) / FADE).clamp(0.0, 1.0) as f32;
        if alpha < 1.0 {
            ui.multiply_opacity(alpha.max(0.05));
            ctx.request_repaint();
        } else {
            state.shown_at = None;
        }
    }
    ctx.data_mut(|data| data.insert_temp(id, state));
}
