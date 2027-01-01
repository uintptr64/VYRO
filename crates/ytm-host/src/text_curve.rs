//! How glyph coverage becomes alpha: DirectWrite's greyscale curve (gamma 1.8,
//! enhanced contrast 1.0), which depends on the colour of the text. epaint's
//! atlas curve is one for all colours, so grey and dark text came out heavy.
//!
//! The pixel shader in `shader.hlsl` does the same sum; this copy is what tests
//! and the comparison sheet use.

use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

/// Whether the painter corrects text itself. The font atlas must then hold the
/// rasteriser's raw coverage. Set before [`crate::run`].
pub fn set_text_correction(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Whether [`set_text_correction`] turned the curve on.
pub fn text_correction() -> bool {
    ON.load(Ordering::Relaxed)
}

/// DirectWrite's alpha-correction ratios for gamma 1.8.
const RATIOS: [f32; 4] = [0.148, -0.894, 1.476, -0.324];

/// The text shader if it could be made; otherwise a log line, and the plain
/// shader draws the font atlas.
pub fn or_plain<T>(made: Result<T, String>) -> Option<T> {
    made.inspect_err(|error| {
        ytm_os::diag::info(&format!(
            "d3d11: text shader failed ({error}); text uses the plain shader"
        ));
    })
    .ok()
}

/// The alpha for `coverage` of a glyph drawn in the sRGB `color` (0 to 1,
/// not premultiplied).
pub fn alpha(coverage: f32, color: [f32; 3]) -> f32 {
    let [r, g, b] = color;
    // Light text on a dark ground gets no extra contrast.
    let k = (3.0 - 4.0 * (0.30 * r + 0.59 * g + 0.11 * b)).clamp(0.0, 1.0);
    let intensity = 0.25 * r + 0.5 * g + 0.25 * b;
    let a = coverage.clamp(0.0, 1.0);
    let a = a * (k + 1.0) / (a * k + 1.0);
    let [x, y, z, w] = RATIOS;
    (a + a * (1.0 - a) * ((x * intensity + y) * a + (z * intensity + w))).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_stay_put_and_the_curve_rises() {
        for grey in [0.0, 0.5, 0.7, 1.0] {
            let color = [grey; 3];
            assert!(alpha(0.0, color).abs() < 1e-6);
            assert!((alpha(1.0, color) - 1.0).abs() < 1e-6);
            let mut last = 0.0;
            for step in 1..=20 {
                let next = alpha(step as f32 / 20.0, color);
                assert!(next >= last, "grey {grey} step {step}");
                last = next;
            }
        }
    }

    #[test]
    fn a_text_shader_that_cannot_be_made_is_done_without() {
        assert_eq!(or_plain(Ok(1)), Some(1));
        assert_eq!(or_plain::<u8>(Err("shader compile: E_FAIL".into())), None);
    }

    #[test]
    fn the_shader_has_the_same_numbers() {
        let shader = include_str!("shader.hlsl");
        let [x, y, z, w] = RATIOS;
        let sums = [
            "saturate(3.0 - 4.0 * dot(col, float3(0.30, 0.59, 0.11)))".to_string(),
            "dot(col, float3(0.25, 0.5, 0.25))".to_string(),
            "t.a * (k + 1.0) / (t.a * k + 1.0)".to_string(),
            format!("(({x} * f - {}) * a + ({z} * f - {}))", -y, -w),
        ];
        for sum in sums {
            assert!(shader.contains(&sum), "{sum}");
        }
        // Worked from the shader's text: coverage, grey level, alpha.
        for (coverage, grey, expected) in [
            (0.5, 1.0, 0.69475),
            (0.5, 0.0, 0.46222),
            (0.25, 0.0, 0.23642),
            (0.5, 0.7, 0.61440),
            (0.75, 1.0, 0.86109),
        ] {
            let got = alpha(coverage, [grey; 3]);
            assert!((got - expected).abs() < 5e-4, "{coverage} {grey}: {got}");
        }
    }

    #[test]
    fn grey_and_dark_text_are_lighter_than_with_one_curve_for_all() {
        let old = |c: f32| 2.0 * c - c * c;
        // White text on black keeps enough weight to read.
        assert!(alpha(0.5, [1.0; 3]) > 0.62);
        // Grey secondary text and black text on the white chips do not swell.
        assert!(alpha(0.5, [0.7; 3]) < old(0.5) - 0.08);
        assert!(alpha(0.5, [0.0; 3]) < 0.55);
    }
}
