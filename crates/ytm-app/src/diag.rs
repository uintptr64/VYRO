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
pub fn line(ctx: &egui::Context, art_bytes: usize, art_budget: usize) -> String {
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
    format!(
        "memory: {memory} artwork={:.1}/{:.1}MiB textures={textures} texture_bytes={:.1}MiB {}",
        art_bytes as f64 / MIB,
        art_budget as f64 / MIB,
        bytes as f64 / MIB,
        RENDERER.get().map_or("renderer=unknown", String::as_str)
    )
}
