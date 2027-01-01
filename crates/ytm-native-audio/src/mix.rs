//! Mixing two tracks block by block. Nothing here allocates.

/// Equal-power gains `(outgoing, incoming)` at `at` of `length` frames, pulled
/// towards equal gain (their sum held at one) by `bend` (0..=1).
pub fn gains(at: usize, length: usize, bend: f32) -> (f32, f32) {
    let t = (at as f32 + 0.5) / length.max(1) as f32;
    let angle = t.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
    let (out, in_) = (angle.cos(), angle.sin());
    let scale = 1.0 - bend + bend / (out + in_);
    (out * scale, in_ * scale)
}

/// The smallest `bend` with which the sum of these two stretches, from `at` of
/// `length` on, has no sample above full scale (or above the louder of the two
/// by itself). A change of the fade law, not a limiter. Worked out once before the overlap sounds, so nothing moves with
/// the level of the music while it plays. 0, plain equal power, for most songs.
#[allow(dead_code)]
pub fn bend(
    outgoing: impl Iterator<Item = f32>,
    incoming: &[f32],
    at: usize,
    length: usize,
) -> f32 {
    bend_gained(outgoing, 1.0, incoming, 1.0, at, length)
}

/// Like [`bend`], for two sources that each carry their own normalization gain.
pub fn bend_gained(
    outgoing: impl Iterator<Item = f32>,
    outgoing_gain: f32,
    incoming: &[f32],
    incoming_gain: f32,
    at: usize,
    length: usize,
) -> f32 {
    let clean = |value: f32| if value.is_finite() { value } else { 0.0 };
    let mut bend = 0.0f32;
    for (index, sample) in outgoing.enumerate() {
        let (out, in_) = gains(at + index / 2, length, 0.0);
        let a = clean(sample * outgoing_gain).abs();
        let b = clean(incoming.get(index).copied().unwrap_or(0.0) * incoming_gain).abs();
        let sum = a * out + b * in_;
        let ceiling = a.max(b).max(1.0);
        if sum > ceiling {
            bend = bend.max((1.0 - ceiling / sum) / (1.0 - 1.0 / (out + in_)));
        }
    }
    bend.min(1.0)
}

/// Adds `incoming` into `block` (which holds the outgoing audio), with the
/// curve at `at` of `length`. `incoming` may be shorter than `block`; the rest
/// counts as silence.
pub fn crossfade(block: &mut [f32], incoming: &[f32], at: usize, length: usize, bend: f32) {
    let clean = |v: f32| if v.is_finite() { v } else { 0.0 };
    for (index, frame) in block.chunks_exact_mut(2).enumerate() {
        let (out, in_) = gains(at + index, length, bend);
        let left = clean(incoming.get(index * 2).copied().unwrap_or(0.0));
        let right = clean(incoming.get(index * 2 + 1).copied().unwrap_or(0.0));
        frame[0] = clean(frame[0]) * out + left * in_;
        frame[1] = clean(frame[1]) * out + right * in_;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: u64, frames: usize, level: f32) -> Vec<f32> {
        let mut state = seed;
        (0..frames * 2)
            .map(|_| {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                ((state >> 40) as f32 / 8_388_608.0 - 1.0) * level
            })
            .collect()
    }

    #[test]
    fn power_stays_constant_and_blocks_join_without_a_seam() {
        let length = 96_000;
        let mut a = noise(1, length, 0.4);
        let b = noise(2, length, 0.4);
        for (block, chunk) in a.chunks_mut(1_920).enumerate() {
            let at = block * 960;
            crossfade(chunk, &b[at * 2..], at, length, 0.0);
        }
        let power =
            |s: &[f32]| s.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / s.len() as f64;
        let want = power(&noise(3, length, 0.4));
        for tenth in a.chunks(19_200) {
            let db = 10.0 * (power(tenth) / want).log10();
            assert!(db.abs() < 0.2, "{db} dB");
        }
    }

    fn tone(level: f32) -> Vec<f32> {
        (0..48_000)
            .flat_map(|i| {
                let v = level * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin();
                [v, v]
            })
            .collect()
    }

    #[test]
    fn two_full_scale_tracks_never_clip_or_step() {
        let tone = tone(1.0);
        let bend = bend(tone.iter().copied(), &tone, 0, 48_000);
        assert!(bend > 0.99, "{bend}");
        let mut out = tone.clone();
        crossfade(&mut out, &tone, 0, 48_000, bend);
        let mut step = 0.0f32;
        for pair in out.chunks_exact(2).map(|f| f[0]).collect::<Vec<_>>().windows(2) {
            assert!(pair[1].abs() <= 1.000_001);
            step = step.max((pair[1] - pair[0]).abs());
        }
        // A full-scale 440 Hz tone itself steps by 0.0576.
        assert!(step < 0.07, "{step}");
    }

    #[test]
    fn quiet_tracks_keep_equal_power_and_overshoots_are_not_pulled_down() {
        let quiet = tone(0.5);
        assert_eq!(bend(quiet.iter().copied(), &quiet, 0, 48_000), 0.0);
        // Over full scale by itself: passed on as it is, not a reason to bend.
        let over = tone(1.2);
        assert_eq!(bend(over.iter().copied(), &[], 0, 48_000), 0.0);
    }

    #[test]
    fn non_numbers_and_a_short_incoming_block_are_safe() {
        let mut block = vec![f32::NAN, 0.5, 0.5, 0.5];
        crossfade(&mut block, &[0.1], 0, 10, 0.0);
        assert!(block.iter().all(|v| v.is_finite()));
    }
}
