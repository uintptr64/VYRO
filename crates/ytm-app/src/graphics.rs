//! Which renderer a start uses. Direct3D 11 is guarded by a marker file: it is
//! written before the renderer starts and removed with the first frame, so a
//! start that never got that far is followed by one on OpenGL.

use std::path::Path;

/// `config.json` key of Settings > General > Graphics.
pub const SETTING: &str = "general.graphics";
/// The setting's value that keeps OpenGL; the others choose how Direct3D
/// presents (`ytm_host::mode`).
pub const COMPATIBILITY: &str = "compatibility";
/// Present while a Direct3D start is unproven, or after one failed.
const MARKER: &str = "graphics-fallback";
/// Said once on the start that falls back.
pub const NOTICE: &str =
    "Graphics had a problem last time, so compatibility graphics (OpenGL) are used this time.";

/// The renderer for this start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Our Direct3D 11 host, else eframe with OpenGL.
    pub d3d11: bool,
    /// Tell the user about a fallback.
    pub notice: bool,
}

/// `--renderer=glow` always wins; `--renderer=d3d11` overrides the setting and
/// `default_on`. A marker from the last start wins over both and is used up.
pub fn plan(
    data_dir: &Path,
    args: &[String],
    setting: Option<&str>,
    default_on: bool,
    available: impl FnOnce() -> Result<(), String>,
) -> Plan {
    let glow = Plan { d3d11: false, notice: false };
    let named = |name: &str| args.iter().any(|arg| arg == name);
    let wanted = named("--renderer=d3d11") || (default_on && setting != Some(COMPATIBILITY));
    if named("--renderer=glow") || !wanted {
        return glow;
    }
    let marker = data_dir.join(MARKER);
    if marker.exists() {
        let _ = std::fs::remove_file(marker);
        return Plan { notice: true, ..glow };
    }
    if let Err(error) = available() {
        ytm_log::warn!("Direct3D 11 unavailable, using glow: {error}");
        return Plan { notice: true, ..glow };
    }
    mark(data_dir);
    Plan { d3d11: true, notice: false }
}

/// Whether the painter corrects text itself, so that the atlas holds raw
/// coverage. Only the D3D11 painter does, and only with its text shader.
pub fn painter_corrects_text(d3d11: bool, shader: impl FnOnce() -> Result<(), String>) -> bool {
    d3d11
        && shader()
            .inspect_err(|error| {
                ytm_log::warn!("text shader failed ({error}); using the plain D3D11 text shader");
            })
            .is_ok()
}

/// The renderer drew its first frame.
pub fn first_frame(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(MARKER));
}

/// The renderer gave up: the next start uses OpenGL.
pub fn mark(data_dir: &Path) {
    if let Err(error) = std::fs::write(data_dir.join(MARKER), b"") {
        ytm_log::warn!("could not write the graphics marker: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_text_shader_leaves_the_curve_to_the_atlas() {
        assert!(painter_corrects_text(true, || Ok(())));
        assert!(!painter_corrects_text(true, || Err("compile".into())));
        assert!(!painter_corrects_text(false, || panic!("not asked on OpenGL")));
    }

    #[test]
    fn a_start_without_a_first_frame_falls_back_once() {
        let dir = std::env::temp_dir().join(format!("ytm-graphics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str], setting| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            plan(&dir, &args, setting, true, || Ok(()))
        };
        let d3d11 = Plan { d3d11: true, notice: false };
        let glow = Plan { d3d11: false, notice: false };
        let fallback = Plan { d3d11: false, notice: true };

        assert_eq!(run(&[], None), d3d11);
        // No first frame: OpenGL once, then Direct3D again.
        assert_eq!(run(&[], None), fallback);
        assert_eq!(run(&[], None), d3d11);
        first_frame(&dir);
        assert_eq!(run(&[], None), d3d11);
        first_frame(&dir);

        assert_eq!(run(&[], Some(COMPATIBILITY)), glow);
        assert_eq!(run(&["--renderer=glow"], None), glow);
        assert_eq!(run(&["--renderer=d3d11"], Some(COMPATIBILITY)), d3d11);
        // The marker also stops a relaunch loop when the renderer was named.
        assert_eq!(run(&["--renderer=d3d11"], None), fallback);
        assert_eq!(plan(&dir, &[], None, true, || Err("none".into())), fallback);
        assert_eq!(plan(&dir, &[], None, false, || Ok(())), glow);
        let _ = std::fs::remove_dir_all(dir);
    }
}
