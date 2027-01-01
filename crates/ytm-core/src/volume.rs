//! The volume scale: what a `0..=100` setting means, everywhere it is set
//! (slider, wheel, keys, media controls, companion, mute).
//!
//! The number matches how loud it sounds: gain = (v/100)^(5/3), so half the
//! number is about half as loud (-10 dB). 0 is silence, 100 is unity.

/// Power of the slider position that gives the gain.
const TAPER: f32 = 5.0 / 3.0;

/// One key press, media key or companion `volumeUp`/`volumeDown`.
pub const VOLUME_KEY_STEP: u8 = 5;

/// One notch of the mouse wheel.
pub const VOLUME_WHEEL_STEP: u8 = 2;

/// The gain for a volume setting.
pub fn volume_gain(volume: u8) -> f32 {
    match volume.min(100) {
        0 => 0.0,
        100 => 1.0,
        v => (f32::from(v) / 100.0).powf(TAPER),
    }
}

/// The setting whose gain is closest to `gain`; anything audible stays audible.
/// Used once, to carry a volume saved on an older scale over to this one.
pub fn volume_for_gain(gain: f32) -> u8 {
    if gain.is_nan() || gain <= 0.0 {
        return 0;
    }
    (100.0 * gain.min(1.0).powf(TAPER.recip())).round().clamp(1.0, 100.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(volume: u8) -> f32 {
        20.0 * volume_gain(volume).log10()
    }

    #[test]
    fn half_the_number_sounds_about_half_as_loud() {
        assert_eq!(volume_gain(0), 0.0);
        assert_eq!(volume_gain(100), 1.0);
        assert_eq!(volume_gain(255), 1.0);
        for v in 0..100 {
            assert!(volume_gain(v + 1) > volume_gain(v), "{v}");
        }
        for (volume, want) in [(50, -10.0), (25, -20.1), (10, -33.3)] {
            assert!((db(volume) - want).abs() < 0.05, "{volume}: {}", db(volume));
        }
    }

    #[test]
    fn a_saved_volume_keeps_its_loudness() {
        for old in 1..=100u8 {
            let linear = f32::from(old) / 100.0;
            for gain in [linear, linear * linear * linear] {
                let new = volume_for_gain(gain);
                // The nearest step; the very bottom of the cubic scale rounds
                // up to the last audible one.
                let exact = 100.0 * gain.powf(0.6);
                assert!((f32::from(new) - exact).abs() <= 0.501 || new == 1, "{old}: {new}");
            }
        }
        assert_eq!(volume_for_gain(0.0), 0);
        assert_eq!(volume_for_gain(1.0), 100);
        assert_eq!(volume_for_gain(0.5), 66);
    }
}
