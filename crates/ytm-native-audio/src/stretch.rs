//! Pitch-preserving playback speed (WSOLA) for stereo `f32` PCM.
//!
//! At normal speed (1x) the input passes through bit-for-bit. At any other
//! speed the signal is time-scaled with waveform-similarity overlap-add: short
//! windowed frames are taken from the input at a shifted analysis hop and
//! overlap-added at a fixed synthesis hop, after searching nearby for the frame
//! whose overlap best matches the previous frame's natural continuation. The
//! waveform's local period is preserved, so voices and instruments keep their
//! pitch while the track plays faster or slower.

use ytm_core::speed::{DEFAULT_PLAYBACK_SPEED, clamp_playback_speed};

/// Synthesis hop (10 ms at 48 kHz): half of the analysis window.
const HOP_SECONDS: f32 = 0.010;
/// How far either side of the nominal analysis position the match is searched.
const SEARCH_SECONDS: f32 = 0.008;

#[derive(Debug, Clone, Copy, Default)]
struct Frame {
    left: f32,
    right: f32,
}

fn clean(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

/// Streaming time-stretcher from stereo interleaved PCM at a fixed rate to the
/// same rate at a different playback speed.
pub struct TimeStretch {
    rate: u32,
    hop: usize,
    window: usize,
    search: usize,
    /// Periodic Hann window of `window` frames (`sin²(πn/window)`).
    hann: Vec<f32>,
    speed: f32,
    /// `false` while speed is 1x and nothing has been buffered (bit-exact
    /// passthrough). Once stretching starts it stays active until reset, so a
    /// live change back to 1x flushes smoothly instead of dropping audio.
    active: bool,
    finished: bool,
    eof: bool,
    input: Vec<Frame>,
    /// Absolute input frame index of `input[0]`.
    base: u64,
    /// Total input frames received so far.
    total_in: u64,
    /// Nominal analysis position for the next frame, in input frames.
    nominal: f64,
    /// Analysis position chosen for the previous frame.
    previous: Option<u64>,
    /// Windowed second half of the previous frame, length `hop`.
    pending: Vec<Frame>,
    /// Target waveform for the current WSOLA search, reused between frames.
    target: Vec<Frame>,
}

impl TimeStretch {
    /// Creates a stretcher for `rate` Hz output at `speed` (clamped to 0.5–2).
    pub fn new(rate: u32, speed: f32) -> Self {
        let mut stretch = Self {
            rate: rate.max(1),
            hop: 1,
            window: 2,
            search: 1,
            hann: Vec::new(),
            speed: DEFAULT_PLAYBACK_SPEED,
            active: false,
            finished: false,
            eof: false,
            input: Vec::new(),
            base: 0,
            total_in: 0,
            nominal: 0.0,
            previous: None,
            pending: Vec::new(),
            target: Vec::new(),
        };
        stretch.reset(rate, speed);
        stretch
    }

    /// Resets for a new stream (or after a seek / device-rate change).
    pub fn reset(&mut self, rate: u32, speed: f32) {
        let rate = rate.clamp(8_000, 384_000);
        self.rate = rate;
        self.hop = ((rate as f32 * HOP_SECONDS).round() as usize).max(1);
        self.window = self.hop * 2;
        self.search = ((rate as f32 * SEARCH_SECONDS).round() as usize).max(1);
        self.hann = (0..self.window)
            .map(|n| {
                let angle = std::f32::consts::PI * n as f32 / self.window as f32;
                angle.sin().powi(2)
            })
            .collect();
        self.speed = clamp_playback_speed(speed);
        self.active = (self.speed - DEFAULT_PLAYBACK_SPEED).abs() > 1e-6;
        self.finished = false;
        self.eof = false;
        self.input.clear();
        self.base = 0;
        self.total_in = 0;
        self.nominal = 0.0;
        self.previous = None;
        self.pending.clear();
        self.target.clear();
    }

    /// The speed currently applied.
    pub fn speed(&self) -> f32 {
        self.speed
    }

    /// `true` while input is passed through unchanged (1x, nothing buffered).
    pub fn is_bypass(&self) -> bool {
        !self.active
    }

    /// Changes the speed live. Audio already buffered is kept and continues
    /// under the new tempo from the next frame on.
    pub fn set_speed(&mut self, speed: f32) {
        let speed = clamp_playback_speed(speed);
        if (speed - self.speed).abs() < 1e-6 {
            return;
        }
        let was_bypass = !self.active;
        self.speed = speed;
        if was_bypass && (speed - DEFAULT_PLAYBACK_SPEED).abs() > 1e-6 {
            self.active = true;
            self.finished = false;
            self.eof = false;
            self.input.clear();
            self.base = 0;
            self.total_in = 0;
            self.nominal = 0.0;
            self.previous = None;
            self.pending.clear();
        }
    }

    /// Processes interleaved stereo samples at the output rate.
    pub fn process(&mut self, samples: Vec<f32>) -> Vec<f32> {
        if !self.active {
            return samples;
        }
        if self.finished || self.eof {
            return Vec::new();
        }
        let frames = samples.len() / 2;
        self.input.reserve(frames);
        for pair in samples.chunks_exact(2) {
            self.input.push(Frame { left: clean(pair[0]), right: clean(pair[1]) });
        }
        self.total_in += frames as u64;
        let mut out = Vec::new();
        self.generate(&mut out);
        self.trim();
        out
    }

    /// Emits the remaining audio at the end of the stream (or before a seek).
    pub fn flush(&mut self) -> Vec<f32> {
        if !self.active || self.finished {
            return Vec::new();
        }
        self.eof = true;
        let mut out = Vec::new();
        if self.total_in > 0 {
            self.generate(&mut out);
            for frame in self.pending.drain(..) {
                out.push(clean(frame.left));
                out.push(clean(frame.right));
            }
        }
        self.finished = true;
        self.input.clear();
        self.pending.clear();
        self.previous = None;
        out
    }

    fn get(&self, index: u64) -> Frame {
        if index < self.base || index >= self.total_in {
            return Frame::default();
        }
        self.input[(index - self.base) as usize]
    }

    /// Produces every frame the buffered input allows.
    fn generate(&mut self, out: &mut Vec<f32>) {
        loop {
            if self.previous.is_none() {
                if self.total_in == 0 {
                    break;
                }
                if !self.eof && self.total_in < self.window as u64 {
                    break;
                }
                // Frame 0: its first half starts the output directly (there is
                // no earlier frame to overlap), its second half is held back.
                for i in 0..self.hop {
                    let frame = self.get(i as u64);
                    out.push(clean(frame.left));
                    out.push(clean(frame.right));
                }
                self.pending.clear();
                self.pending.reserve(self.hop);
                for i in 0..self.hop {
                    let frame = self.get((self.hop + i) as u64);
                    let weight = self.hann[self.hop + i];
                    self.pending
                        .push(Frame { left: frame.left * weight, right: frame.right * weight });
                }
                self.previous = Some(0);
                self.nominal += self.hop as f64 * f64::from(self.speed);
                continue;
            }
            if self.nominal >= self.total_in as f64 {
                break;
            }
            if !self.eof {
                let need = self.nominal.ceil() as u64 + self.search as u64 + self.window as u64;
                if self.total_in < need {
                    break;
                }
            }
            let previous = self.previous.unwrap_or(0);
            let analysis = self.choose_analysis(previous, self.nominal);
            let mut next_pending = Vec::with_capacity(self.hop);
            for i in 0..self.hop {
                let before = self.pending.get(i).copied().unwrap_or_default();
                let frame = self.get(analysis + i as u64);
                let weight = self.hann[i];
                out.push(clean(before.left + frame.left * weight));
                out.push(clean(before.right + frame.right * weight));
                let tail = self.get(analysis + (self.hop + i) as u64);
                let tail_weight = self.hann[self.hop + i];
                next_pending
                    .push(Frame { left: tail.left * tail_weight, right: tail.right * tail_weight });
            }
            self.pending = next_pending;
            self.previous = Some(analysis);
            self.nominal += self.hop as f64 * f64::from(self.speed);
        }
    }

    /// The analysis frame near `nominal` whose first half best matches the
    /// previous frame's second half (natural continuation).
    fn choose_analysis(&mut self, previous: u64, nominal: f64) -> u64 {
        let nominal_i = nominal.round().max(0.0) as i64;
        let search = self.search as i64;
        let mut low = (nominal_i - search).max(0);
        let mut high = (nominal_i + search).max(0);
        if self.eof && self.total_in > 0 {
            high = high.min(self.total_in.saturating_sub(1) as i64);
            low = low.min(high);
        }
        if low > high {
            return nominal_i.max(0) as u64;
        }
        self.target.clear();
        for i in 0..self.hop {
            let frame = self.get(previous + self.hop as u64 + i as u64);
            self.target.push(frame);
        }
        let energy: f32 = self
            .target
            .iter()
            .map(|frame| frame.left * frame.left + frame.right * frame.right)
            .sum();
        if energy < 1e-12 {
            // Nothing to match (silence): stay at the nominal position instead
            // of drifting to one edge of the search range.
            return nominal_i.clamp(low, high).max(0) as u64;
        }
        let normal = self.target_norm(energy);
        let score = |candidate: i64| -> f32 {
            let mut dot = 0.0f32;
            let mut candidate_energy = 0.0f32;
            for (i, wanted) in self.target.iter().enumerate() {
                let frame = self.get(candidate as u64 + i as u64);
                dot += wanted.left * frame.left + wanted.right * frame.right;
                candidate_energy += frame.left * frame.left + frame.right * frame.right;
            }
            let similarity = dot / (normal * candidate_energy.sqrt() + 1e-12);
            // A tiny preference for the nominal position breaks exact ties on
            // periodic signals without disturbing real matches.
            let distance = (candidate - nominal_i).abs() as f32 / self.search.max(1) as f32;
            similarity - 1e-4 * distance
        };
        // Coarse search (every second sample), then refine the best window to
        // the exact sample: the same stereo search at about half the work.
        let mut best = low;
        let mut best_score = f32::NEG_INFINITY;
        let mut candidate = low;
        while candidate <= high {
            let value = score(candidate);
            if value > best_score {
                best_score = value;
                best = candidate;
            }
            candidate += 2;
        }
        let refine_low = best.saturating_sub(2).max(low);
        let refine_high = (best + 2).min(high);
        for candidate in refine_low..=refine_high {
            let value = score(candidate);
            if value > best_score {
                best_score = value;
                best = candidate;
            }
        }
        best.max(0) as u64
    }

    fn target_norm(&self, energy: f32) -> f32 {
        energy.sqrt().max(1e-12)
    }

    /// Drops input that no longer affects the next frame.
    fn trim(&mut self) {
        let Some(previous) = self.previous else { return };
        let next_min = (self.nominal.round() as i64 - self.search as i64).max(0) as u64;
        let keep_from = (previous + self.hop as u64).min(next_min);
        if keep_from > self.base {
            let drop = (keep_from - self.base).min(self.input.len() as u64) as usize;
            self.input.drain(..drop);
            self.base += drop as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn sine(hz: f32, seconds: f32) -> Vec<f32> {
        let frames = (seconds * RATE as f32) as usize;
        (0..frames)
            .flat_map(|i| {
                let value = 0.4 * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin();
                [value, value]
            })
            .collect()
    }

    fn run(speed: f32, input: &[f32]) -> Vec<f32> {
        let mut stretch = TimeStretch::new(RATE, speed);
        let mut out = Vec::new();
        for chunk in input.chunks(960 * 2) {
            out.extend(stretch.process(chunk.to_vec()));
        }
        out.extend(stretch.flush());
        out
    }

    fn left(samples: &[f32]) -> Vec<f32> {
        samples.iter().step_by(2).copied().collect()
    }

    fn magnitude(samples: &[f32], hz: f32) -> f32 {
        let mut real = 0.0f64;
        let mut imag = 0.0f64;
        for (i, &sample) in samples.iter().enumerate() {
            let angle = std::f64::consts::TAU * f64::from(hz) * i as f64 / f64::from(RATE);
            real += f64::from(sample) * angle.cos();
            imag += f64::from(sample) * angle.sin();
        }
        ((real * real + imag * imag).sqrt() / samples.len().max(1) as f64) as f32
    }

    #[test]
    fn normal_speed_passes_through_bit_exact() {
        let input = sine(440.0, 0.25);
        let mut stretch = TimeStretch::new(RATE, 1.0);
        assert!(stretch.is_bypass());
        let out = stretch.process(input.clone());
        assert_eq!(out, input);
        assert!(stretch.flush().is_empty());
    }

    #[test]
    fn speed_scales_duration_and_preserves_pitch() {
        let input = sine(440.0, 1.0);
        for speed in [0.5, 0.75, 1.25, 1.5, 2.0] {
            let out = run(speed, &input);
            let frames = out.len() / 2;
            let wanted = (RATE as f32 / speed) as usize;
            let hop = (RATE as f32 * HOP_SECONDS) as usize;
            assert!(
                frames.abs_diff(wanted) <= hop * 2,
                "{speed}x: {frames} frames, wanted {wanted}"
            );
            let mono = left(&out);
            let middle = &mono[hop * 2..mono.len().saturating_sub(hop * 2)];
            let peak = middle.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(peak > 0.2, "{speed}x: peak {peak}");
            // The pitch stays at 440 Hz; a resampler would move it to 440*speed.
            let kept = magnitude(middle, 440.0);
            let shifted = magnitude(middle, 440.0 * speed);
            let slowed = magnitude(middle, 440.0 / speed);
            println!(
                "{speed}x: {frames} frames, 440 {kept:.4}, shifted {shifted:.4}, slowed {slowed:.4}"
            );
            assert!(kept > shifted * 4.0, "{speed}x: kept {kept}, shifted {shifted}");
            assert!(kept > slowed * 4.0, "{speed}x: kept {kept}, slowed {slowed}");
            assert!(out.iter().all(|sample| sample.is_finite()));
        }
    }

    #[test]
    fn live_speed_change_keeps_the_stream_flowing() {
        let input = sine(440.0, 2.0);
        let mut stretch = TimeStretch::new(RATE, 1.0);
        // Stereo interleaved: a quarter of the samples is 0.5 s.
        let half = input.len() / 4;
        let mut out = stretch.process(input[..half].to_vec());
        // 0.5 s at 1x was passed straight through.
        assert_eq!(out.len(), half);
        stretch.set_speed(2.0);
        out.extend(stretch.process(input[half..].to_vec()));
        out.extend(stretch.flush());
        let frames = out.len() / 2;
        // 0.5 s at 1x + 1.5 s at 2x = 1.25 s (plus one window tail).
        let wanted = (1.25 * RATE as f32) as usize;
        let hop = (RATE as f32 * HOP_SECONDS) as usize;
        assert!(frames.abs_diff(wanted) <= hop * 2, "{frames} vs {wanted}");
        let mono = left(&out);
        let tail = &mono[mono.len() / 2..mono.len() - hop * 2];
        assert!(magnitude(tail, 440.0) > 0.05, "audio continued after the change");
    }

    #[test]
    fn speed_changes_clamp_and_survive_flush() {
        let mut stretch = TimeStretch::new(RATE, 1.0);
        stretch.set_speed(99.0);
        assert_eq!(stretch.speed(), 2.0);
        assert!(!stretch.is_bypass());
        stretch.set_speed(f32::NAN);
        assert_eq!(stretch.speed(), 1.0);
        let mut short = sine(440.0, 0.02);
        short.truncate(200);
        let mut out = stretch.process(short);
        out.extend(stretch.flush());
        assert!(!out.is_empty());
        assert!(out.iter().all(|sample| sample.is_finite()));
        assert!(stretch.flush().is_empty(), "flush is idempotent");
        stretch.reset(RATE, 1.0);
        assert!(stretch.is_bypass());
        assert!(stretch.flush().is_empty());
    }

    #[test]
    fn silent_and_tiny_inputs_stay_bounded() {
        let silence = vec![0.0f32; 2 * 1_000];
        let out = run(2.0, &silence);
        assert!(out.len() <= 2 * 2_000);
        assert!(out.iter().all(|sample| *sample == 0.0));
        let mut stretch = TimeStretch::new(RATE, 0.5);
        let out = stretch.process(vec![0.5, -0.5]);
        let mut all = out;
        all.extend(stretch.flush());
        assert!(all.len() <= 2 * 4 * (RATE as f32 * HOP_SECONDS) as usize);
        assert!(all.iter().all(|sample| sample.is_finite()));
    }
    #[test]
    fn stereo_anti_phase_bass_survives_stretching() {
        let frames = RATE as usize;
        let input: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let bass = 0.4 * (std::f32::consts::TAU * 60.0 * t).sin();
                let mid = 0.2 * (std::f32::consts::TAU * 300.0 * t).sin();
                [bass + mid, -bass + mid]
            })
            .collect();
        for speed in [0.5, 0.75, 1.5, 2.0] {
            let out = run(speed, &input);
            let left: Vec<f32> = out.iter().step_by(2).copied().collect();
            let hop = (RATE as f32 * HOP_SECONDS) as usize;
            let middle = &left[hop * 2..left.len().saturating_sub(hop * 2)];
            let bass = magnitude(middle, 60.0);
            let mid = magnitude(middle, 300.0);
            println!("{speed}x anti-phase: 60 Hz {bass:.4}, 300 Hz {mid:.4}");
            assert!((bass - 0.2).abs() < 0.03, "{speed}x bass {bass}");
            assert!((mid - 0.1).abs() < 0.03, "{speed}x mid {mid}");
            // The sum of the two must stay even, not fade in and out.
            let window = (RATE as usize / 10).min(middle.len() / 2).max(1);
            let mut rms_values = Vec::new();
            for chunk in middle.chunks(window) {
                if chunk.len() == window {
                    let rms =
                        (chunk.iter().map(|v| v * v).sum::<f32>() / chunk.len() as f32).sqrt();
                    rms_values.push(rms);
                }
            }
            let min = rms_values.iter().copied().fold(f32::MAX, f32::min);
            let max = rms_values.iter().copied().fold(0.0f32, f32::max);
            assert!(max / min.max(1e-6) < 1.35, "{speed}x envelope {min}..{max}");
        }
    }
}
