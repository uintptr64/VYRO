//! A small window host for egui, used instead of eframe where Direct3D 11 is the
//! renderer. It covers what the app uses of eframe: the root window, immediate
//! child viewports, viewport commands, IME, clipboard, cursors, AccessKit,
//! repaint scheduling and hidden/minimised frames.
//!
//! Windows paints with Direct3D 11. Elsewhere the painter draws nothing, so the
//! host logic itself can still be run and tested.

pub mod animate;
pub mod batch;
pub mod frames;
pub mod geometry;
pub mod mode;
pub mod occlusion;
pub mod offload;
pub mod recovery;
pub mod schedule;
pub mod text_curve;

#[cfg(target_os = "windows")]
mod d3d11;
mod display;
mod host;
mod painter;

pub use animate::Animation;
pub use display::last_display;
pub use host::{FrameTimes, HostApp, OFFLOAD_AFTER, run};
pub use text_curve::{set_text_correction, text_correction};

/// What the renderer holds of the graphics card's memory, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuMemory {
    /// This process's use of the adapter's own memory, as DXGI counts it.
    pub local: u64,
    /// Its use of system memory the adapter reaches.
    pub non_local: u64,
    /// Size of the swap chains' buffers.
    pub swapchain: u64,
}

/// `None` without a Direct3D 11 painter on this thread, the UI thread.
pub fn gpu_memory() -> Option<GpuMemory> {
    #[cfg(target_os = "windows")]
    {
        d3d11::memory()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Whether a Direct3D 11 device (hardware or WARP) can be created. Call before
/// [`run`] so the caller can still fall back to another renderer.
pub fn available() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        d3d11::probe()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// Whether the per-colour text shader can be made. If not, the font atlas must
/// carry the curve itself: the painter draws it with the plain shader.
pub fn text_shader_available() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        d3d11::probe_text_shader()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}
