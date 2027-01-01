//! Waveform-similarity overlap-add (WSOLA), used for spoken tracks.
//!
//! Short windowed frames are taken from the input at a shifted analysis hop and
//! overlap-added at a fixed synthesis hop, after searching nearby for the frame
//! whose overlap best matches the previous frame's natural continuation. Whole
//! pitch periods are kept as they are, so a single voice stays crisp; mixed
//! music is better served by the phase vocoder in [`crate::stretch`].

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
pub(crate) struct Wsola {
    rate: u32,
    hop: usize,
    window: usize,
    search: usize,
    /// Periodic Hann window of `window` frames (`sin²(πn/window)`).
    hann: Vec<f32>,
    speed: f32,
    /// `false` while speed is 1x and nothing has been buffered (bit-exact
    /// passthrough). A live change back to 1x returns to it.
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

impl Wsola {
    /// Creates a stretcher for `rate` Hz output at `speed` (clamped to 0.5–2).
    pub(crate) fn new(rate: u32, speed: f32) -> Self {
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
    pub(crate) fn reset(&mut self, rate: u32, speed: f32) {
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
    pub(crate) fn speed(&self) -> f32 {
        self.speed
    }

    /// `true` while input is passed through unchanged (1x, nothing buffered).
    pub(crate) fn is_bypass(&self) -> bool {
        !self.active
    }

    /// Changes the speed live. Audio already buffered is kept and continues
    /// under the new tempo from the next frame on.
    pub(crate) fn set_speed(&mut self, speed: f32) {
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
    pub(crate) fn process(&mut self, samples: Vec<f32>) -> Vec<f32> {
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
        if self.speed == DEFAULT_PLAYBACK_SPEED {
            self.return_to_bypass(&mut out);
        }
        out
    }

    /// `true` while no input has been taken since the last start.
    pub(crate) fn is_unfed(&self) -> bool {
        self.total_in == 0
    }

    /// Completes the last frame with its own continuation, which restores the
    /// input exactly, and passes the rest of the buffered input through.
    fn return_to_bypass(&mut self, out: &mut Vec<f32>) {
        let from = match self.previous {
            Some(previous) => {
                let from = previous + self.hop as u64;
                if self.total_in < from + self.hop as u64 {
                    return;
                }
                for (i, before) in self.pending.iter().enumerate() {
                    let frame = self.get(from + i as u64);
                    let weight = self.hann[i];
                    out.push(before.left + frame.left * weight);
                    out.push(before.right + frame.right * weight);
                }
                from + self.hop as u64
            }
            None => self.base,
        };
        for index in from..self.total_in {
            let frame = self.get(index);
            out.push(frame.left);
            out.push(frame.right);
        }
        self.active = false;
        self.input.clear();
        self.pending.clear();
        self.base = 0;
        self.total_in = 0;
        self.nominal = 0.0;
        self.previous = None;
    }

    /// Emits the remaining audio at the end of the stream (or before a seek).
    pub(crate) fn flush(&mut self) -> Vec<f32> {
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
