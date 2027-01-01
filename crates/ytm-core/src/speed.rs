//! Playback speed: the allowed range, the selectable steps and their labels.
//!
//! The stored setting is `playback.speed`, a number from 0.5 to 2.0 (1.0 is
//! normal speed). The UI offers [`PLAYBACK_SPEED_CHOICES`]; the audio engine
//! accepts any value in the range and clamps anything else, so a hand-edited
//! file can never ask for silence or a runaway tempo.

/// Slowest playback speed (0.5x).
pub const MIN_PLAYBACK_SPEED: f32 = 0.5;
/// Fastest playback speed (2.0x).
pub const MAX_PLAYBACK_SPEED: f32 = 2.0;
/// Normal playback speed (1.0x).
pub const DEFAULT_PLAYBACK_SPEED: f32 = 1.0;

/// The steps the player bar and Settings offer, in display order.
pub const PLAYBACK_SPEED_CHOICES: [f32; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// Keeps a speed inside the allowed range; a non-number becomes 1x.
pub fn clamp_playback_speed(speed: f32) -> f32 {
    if !speed.is_finite() {
        return DEFAULT_PLAYBACK_SPEED;
    }
    speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
}

/// The numeric part of a speed label, without the trailing `x` (for example
/// `0.5`, `1`, `1.25`, `2`). Also used for stable probe names.
pub fn playback_speed_key(speed: f32) -> String {
    let speed = clamp_playback_speed(speed);
    let rounded = (speed * 100.0).round() / 100.0;
    let text = format!("{rounded:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The label shown on the speed control and in its menu (for example `1x`,
/// `1.25x`, `2x`).
pub fn playback_speed_label(speed: f32) -> String {
    format!("{}x", playback_speed_key(speed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_range_and_broken_values_are_clamped_or_defaulted() {
        assert_eq!(clamp_playback_speed(0.0), MIN_PLAYBACK_SPEED);
        assert_eq!(clamp_playback_speed(-3.0), MIN_PLAYBACK_SPEED);
        assert_eq!(clamp_playback_speed(0.49), MIN_PLAYBACK_SPEED);
        assert_eq!(clamp_playback_speed(9.0), MAX_PLAYBACK_SPEED);
        assert_eq!(clamp_playback_speed(f32::NAN), DEFAULT_PLAYBACK_SPEED);
        assert_eq!(clamp_playback_speed(f32::INFINITY), DEFAULT_PLAYBACK_SPEED);
        assert_eq!(clamp_playback_speed(1.25), 1.25);
    }

    #[test]
    fn labels_are_compact_and_cover_the_choices() {
        let labels: Vec<String> =
            PLAYBACK_SPEED_CHOICES.iter().map(|&speed| playback_speed_label(speed)).collect();
        assert_eq!(labels, ["0.5x", "0.75x", "1x", "1.25x", "1.5x", "1.75x", "2x"]);
        let keys: Vec<String> =
            PLAYBACK_SPEED_CHOICES.iter().map(|&speed| playback_speed_key(speed)).collect();
        assert_eq!(keys, ["0.5", "0.75", "1", "1.25", "1.5", "1.75", "2"]);
        assert_eq!(playback_speed_label(1.0001), "1x");
        assert_eq!(playback_speed_label(0.1), "0.5x");
        assert_eq!(playback_speed_label(3.0), "2x");
        assert!(PLAYBACK_SPEED_CHOICES.contains(&MIN_PLAYBACK_SPEED));
        assert!(PLAYBACK_SPEED_CHOICES.contains(&DEFAULT_PLAYBACK_SPEED));
        assert!(PLAYBACK_SPEED_CHOICES.contains(&MAX_PLAYBACK_SPEED));
    }
}
