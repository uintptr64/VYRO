//! One-line memory/renderer attribution for the log and "Copy build info".

use std::sync::OnceLock;

static RENDERER: OnceLock<String> = OnceLock::new();

/// Records the OpenGL GPU strings; call once while the context is current.
pub fn record_gl_renderer() {
    let line = match ytm_os::diag::current_gl_strings() {
        Some([vendor, renderer, version]) => {
            format!("renderer=glow gpu_vendor=\"{vendor}\" gpu=\"{renderer}\" gl=\"{version}\"")
        }
        None => "renderer=glow gpu_vendor=unknown".to_string(),
    };
    set_renderer(line);
}

/// Records the `renderer=…` part of the diagnostics line.
pub fn set_renderer(line: String) {
    let _ = RENDERER.set(line);
}

/// Process memory, texture use and renderer as one line. Contains no personal data.
pub fn line(
    ctx: &egui::Context,
    art_bytes: usize,
    art_budget: usize,
    (pages, page_bytes): (usize, usize),
    hidden: bool,
) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let memory = match ytm_os::diag::process_memory() {
        Some(m) => format!(
            "private_ws={:.1}MiB private_bytes={:.1}MiB working_set={:.1}MiB",
            m.private_working_set as f64 / MIB,
            m.private_bytes as f64 / MIB,
            m.working_set as f64 / MIB
        ),
        None => "private_ws=unknown private_bytes=unknown working_set=unknown".to_string(),
    };
    let (textures, bytes) = {
        let manager = ctx.tex_manager();
        let manager = manager.read();
        manager
            .allocated()
            .fold((0usize, 0usize), |(n, b), (_, meta)| (n + 1, b + meta.bytes_used()))
    };
    let heap = ytm_os::diag::heap_memory().map_or_else(String::new, |h| {
        format!(
            " heap={:.1}MiB heap_committed={:.1}MiB peak_private={:.1}MiB",
            h.allocated as f64 / MIB,
            h.committed as f64 / MIB,
            h.peak_private_bytes as f64 / MIB
        )
    });
    let [atlas_w, atlas_h] = ctx.fonts(|fonts| fonts.font_image_resolution());
    // System font files, mapped: shared file pages, not private memory.
    let fonts: usize = ctx.fonts(|fonts| {
        fonts
            .definitions()
            .font_data
            .iter()
            .filter(|(name, _)| name.starts_with("ytm-system-") || *name == "ytm-ui-segoe")
            .map(|(_, data)| data.bytes().len())
            .sum()
    });
    let gpu = ytm_host::gpu_memory().map_or_else(String::new, |g| {
        format!(
            " gpu_local={:.1}MiB gpu_shared={:.1}MiB swapchain={:.1}MiB",
            g.local as f64 / MIB,
            g.non_local as f64 / MIB,
            g.swapchain as f64 / MIB
        )
    });
    let minimized = ctx.input(|input| input.viewport().minimized == Some(true));
    let state = match (minimized, hidden) {
        (true, _) => "minimized",
        (false, true) => "hidden",
        (false, false) => "visible",
    };
    format!(
        "memory: {memory}{heap} artwork={:.1}/{:.1}MiB textures={textures} \
         texture_bytes={:.1}MiB atlas={:.1}MiB font_files={:.1}MiB pages={pages} \
         page_bytes={:.1}MiB{gpu} state={state} {}",
        art_bytes as f64 / MIB,
        art_budget as f64 / MIB,
        bytes as f64 / MIB,
        (atlas_w * atlas_h * 4) as f64 / MIB,
        fonts as f64 / MIB,
        page_bytes as f64 / MIB,
        RENDERER.get().map_or("renderer=unknown", String::as_str)
    )
}
