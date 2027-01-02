//! Redrawing small animations without running the UI.
//!
//! The UI leaves a paint callback where something moves. The host keeps the last
//! frame's triangles and, on a tick, replaces only the callbacks' meshes, so
//! whatever lies above them stays above them. With a swap chain that keeps its
//! buffers it also draws and presents only the rectangles they cover.

use std::time::Duration;

use egui::emath::TSTransform;
use egui::epaint::{ClippedShape, Mesh, PaintCallback, Primitive};
use egui::{ClippedPrimitive, Context, Shape};

use crate::geometry::scissor;

/// Buffers of each swap chain.
pub const BUFFERS: u32 = 2;

/// Shapes of one callback now, and how long until they change.
pub type Animation = (Vec<Shape>, Option<Duration>);

/// Where the callbacks sit among a frame's primitives.
pub type Slots = Vec<(usize, PaintCallback)>;

pub fn take_slots(primitives: &[ClippedPrimitive]) -> Slots {
    primitives
        .iter()
        .enumerate()
        .filter_map(|(index, clipped)| match &clipped.primitive {
            Primitive::Callback(callback) => Some((index, callback.clone())),
            _ => None,
        })
        .collect()
}

/// Puts the current mesh of every slot in its place and returns how long until
/// the first of them changes. A callback nobody answers for stays as it was.
pub fn fill(
    ctx: &Context,
    primitives: &mut [ClippedPrimitive],
    slots: &Slots,
    pixels_per_point: f32,
    mut animate: impl FnMut(&PaintCallback) -> Option<Animation>,
) -> Option<Duration> {
    let mut again: Option<Duration> = None;
    for (index, callback) in slots {
        let Some((shapes, next)) = animate(callback) else { continue };
        let Some(slot) = primitives.get_mut(*index) else { continue };
        let clip_rect = slot.clip_rect;
        let shapes = shapes
            .into_iter()
            .map(|shape| ClippedShape {
                clip_rect,
                shape,
                transform_after_tessellation: TSTransform::IDENTITY,
            })
            .collect();
        // One clip rectangle and one texture, so at most one mesh comes out.
        let mesh = ctx.tessellate(shapes, pixels_per_point).into_iter().next();
        slot.primitive = mesh.map_or_else(|| Primitive::Mesh(Mesh::default()), |m| m.primitive);
        again = match (again, next) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    again
}

/// Physical `[left, top, right, bottom]` of everything a tick may change.
pub fn damage(
    primitives: &[ClippedPrimitive],
    slots: &Slots,
    pixels_per_point: f32,
    size: [u32; 2],
) -> Vec<[u32; 4]> {
    slots
        .iter()
        .filter_map(|(index, callback)| {
            let clip = primitives.get(*index)?.clip_rect;
            // Margin for soft edges and pixel-snapped glyph bounds: a tiny
            // rounded bar can stick out almost two physical pixels past the
            // callback rect after snapping.
            scissor(callback.rect.expand(2.0).intersect(clip), pixels_per_point, size)
        })
        .collect()
}

/// Turns partial drawing off for the rest of the session after anything went
/// wrong with the graphics device or a partial present.
#[derive(Debug, Default)]
pub struct PartialSwitch(bool);

impl PartialSwitch {
    pub fn on(&self) -> bool {
        !self.0
    }

    /// `true` the first time, which is when it is worth a log line.
    pub fn fail(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }
}

/// How many presents in a row left a picture that differs from today's only
/// inside the animated rectangles. Once every buffer of the chain is one of
/// them, a tick may draw just those rectangles.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Age(u32);

impl Age {
    /// The next tick may be partial.
    pub fn partial(self) -> bool {
        self.0 >= BUFFERS
    }

    /// A frame reached the screen; `tick`: only the animations moved.
    pub fn presented(&mut self, tick: bool) {
        self.0 = if tick { self.0.saturating_add(1) } else { 1 };
    }

    /// The buffers are new, or what they hold is unknown.
    pub fn reset(&mut self) {
        self.0 = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_ends_partial_drawing_and_is_said_once() {
        let mut switch = PartialSwitch::default();
        assert!(switch.on());
        assert!(switch.fail() && !switch.on());
        assert!(!switch.fail() && !switch.on());
    }

    #[test]
    fn partial_only_after_every_buffer_holds_the_picture() {
        let mut age = Age::default();
        age.presented(false);
        assert!(!age.partial(), "the other buffer is a frame behind");
        age.presented(true);
        assert!(age.partial());
        age.presented(true);
        assert!(age.partial());
        age.presented(false);
        assert!(!age.partial(), "a full frame starts over");
        age.reset();
        age.presented(true);
        age.presented(true);
        assert!(age.partial(), "two whole redraws fill both buffers");
    }
}
