//! What the host needs from a renderer.

use std::sync::Arc;

use egui::{ClippedPrimitive, TextureId, epaint::ImageDelta};
use winit::window::Window;

/// What differs from the frame already in every buffer, for a tick that may
/// draw only the damaged rectangles.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub struct Partial<'a> {
    /// Physical `[left, top, right, bottom]` rectangles that changed.
    pub damage: &'a [[u32; 4]],
    /// Indices of primitives whose meshes changed since the full frame.
    pub changed: &'a [usize],
}

/// Outcome of painting one window.
#[derive(Debug, PartialEq, Eq)]
pub enum Painted {
    /// Presented.
    Yes,
    /// Nothing of the window can be seen; see [`crate::occlusion`].
    Covered,
    /// The device is gone; textures and surfaces must be rebuilt.
    DeviceLost,
}

pub trait Painter: Sized {
    /// Per-window swap chain.
    type Surface;

    /// `renderer=… gpu=…` text for diagnostics.
    fn describe(&self) -> String;
    fn surface(&mut self, window: &Arc<Window>) -> Result<Self::Surface, String>;
    fn set_texture(&mut self, id: TextureId, delta: &ImageDelta);
    fn free_texture(&mut self, id: TextureId);
    /// Blocks, without spinning, until the surface can take another frame.
    fn wait(&mut self, surface: &mut Self::Surface);
    fn draw(
        &mut self,
        surface: &mut Self::Surface,
        size: [u32; 2],
        pixels_per_point: f32,
        primitives: &[ClippedPrimitive],
        // Only these rectangles and primitives differ from what every buffer
        // holds. A painter may ignore it and draw everything.
        partial: Option<Partial<'_>>,
    ) -> Painted;
    /// Shows the drawn frame for at least `interval` display refreshes.
    fn present(&mut self, surface: &mut Self::Surface, interval: u32) -> Painted;
    /// The device behind the surfaces is gone: an unchanged picture must be
    /// drawn again all the same.
    fn removed(&self) -> bool {
        false
    }
    /// Whether steps may still draw only what moved.
    fn can_draw_partly(&self) -> bool {
        true
    }
    /// Whether the frame last drawn covers only the damaged rectangles.
    fn partial(&self, _surface: &Self::Surface) -> bool {
        false
    }
    /// Asks, without presenting, whether a covered window is still covered.
    /// Only a clear "covered" may say [`Painted::Covered`].
    fn test(&mut self, _surface: &mut Self::Surface) -> Painted {
        Painted::Yes
    }
    /// Size of the buffers that are presented.
    fn backbuffer(&self, _surface: &Self::Surface) -> Option<[u32; 2]> {
        None
    }
    /// The drawn, not yet presented frame of this window.
    fn capture(&mut self, _surface: &mut Self::Surface) -> Option<egui::ColorImage> {
        None
    }
    /// Whether presenting is paced by the display.
    fn paced(&self) -> bool;
    /// Gives driver memory back after surfaces were dropped.
    fn trim(&mut self);
    /// Time left before [`Painter::recover`] will try again.
    fn backoff(&self) -> Option<std::time::Duration> {
        None
    }
    /// Rebuilds a lost device; `false` while it should be retried later.
    fn recover(&mut self) -> Result<(), std::time::Duration>;
}

/// Draws nothing: lets the host run where Direct3D does not exist.
#[cfg(not(target_os = "windows"))]
#[derive(Default)]
pub struct NullPainter;

#[cfg(not(target_os = "windows"))]
impl Painter for NullPainter {
    type Surface = ();

    fn describe(&self) -> String {
        "renderer=none (host test)".into()
    }
    fn surface(&mut self, _: &Arc<Window>) -> Result<(), String> {
        Ok(())
    }
    fn set_texture(&mut self, _: TextureId, _: &ImageDelta) {}
    fn free_texture(&mut self, _: TextureId) {}
    fn wait(&mut self, (): &mut ()) {}
    fn draw(
        &mut self,
        (): &mut (),
        _: [u32; 2],
        _: f32,
        _: &[ClippedPrimitive],
        _: Option<Partial<'_>>,
    ) -> Painted {
        Painted::Yes
    }
    fn present(&mut self, (): &mut (), _: u32) -> Painted {
        Painted::Yes
    }
    fn paced(&self) -> bool {
        false
    }
    fn trim(&mut self) {}
    fn recover(&mut self) -> Result<(), std::time::Duration> {
        Ok(())
    }
}
