//! Pitch-preserving playback speed for stereo `f32` PCM.
//!
//! At normal speed (1x) the input passes through bit-for-bit. At any other
//! speed the signal is time-scaled with a streaming STFT phase vocoder:
//! 60 ms Hann-windowed frames are analysed at an analysis hop of
//! `10 ms * speed` and overlap-added at a fixed 10 ms synthesis hop (83%
//! overlap, exact per-sample overlap-add normalization). Each spectral peak's
//! phase advance over one synthesis hop is measured on the input, and the
//! resulting rotation is applied to the bins around the peak in both channels
//! (identity phase locking, Laroche-Dolson). Neighbouring bins and left and
//! right keep the input's phase relations, which avoids the "phasiness" of an
//! unlocked vocoder and keeps the stereo image in place.
//!
//! A short attack detector on the high-passed signal locks the analysis
//! position to the nominal timeline around detected transients and gives the
//! rising spectral peaks the input's own phases, so clicks and note attacks
//! are reproduced sharply while the steady sound under them carries on. The
//! internal speed is ramped over a few frames on live
//! changes, and a small output hold-back trims the stream to its exact
//! duration and fades the end. The first and last vocoder frames crossfade
//! with the input, so leaving 1x and returning to it do not click.
//!
//! Spoken tracks ([`TimeStretch::set_speech`]) use time-domain WSOLA instead,
//! which keeps the pulses of a single voice sharper than the vocoder does.

use ytm_core::speed::{DEFAULT_PLAYBACK_SPEED, clamp_playback_speed};

use crate::wsola::Wsola;

/// Synthesis hop (10 ms at 48 kHz) and analysis window length (60 ms, 83%
/// overlap). The long window resolves low voices (80 Hz) and keeps formant
/// and chord partials well separated for the phase vocoder.
const HOP_SECONDS: f32 = 0.010;
const WINDOW_HOPS: usize = 6;
/// Fade applied to the very end of the stream (and after a truncated flush).
const FADE_SECONDS: f32 = 0.005;
/// Speed ramp per frame when the requested speed changes live.
const SPEED_RAMP: f32 = 0.5;
/// Onset detector time constants and thresholds. The detector runs on the
/// first difference (a cheap high-pass) so low-frequency pitch pulses and
/// beating bass chords do not read as attacks. `fast` tracks short-time
/// energy and `slow` a ~40 ms average; a transient is a burst whose fast
/// energy exceeds `ONSET_RATIO` times the running average. Steady tones,
/// vowels and chords stay below the ratio (their fast/slow ratio is under
/// ~4.5) while clicks, plucks and consonants clear it by a wide margin, so
/// only genuine attacks reset the synthesis phase.
const ONSET_FAST_SECONDS: f32 = 0.0015;
const ONSET_SLOW_SECONDS: f32 = 0.040;
const ONSET_RATIO: f32 = 6.0;
const ONSET_FLOOR: f32 = 1e-6;
/// Power rise within one hop that marks a spectral peak as part of an attack.
const ATTACK_RISE: f32 = 4.0;
const ONSET_HOLD_SECONDS: f32 = 0.010;
/// Ignore the first few milliseconds while the running average fills.
const ONSET_WARMUP_SECONDS: f32 = 0.020;

#[derive(Debug, Clone, Copy, Default)]
struct Frame {
    left: f32,
    right: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Stereo {
    left: f32,
    right: f32,
}

fn clean(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

/// Minimal pure-Rust radix-2 FFT with precomputed twiddles.
struct Fft {
    n: usize,
    rev: Vec<u32>,
    cos: Vec<f32>,
    sin: Vec<f32>,
}

impl Fft {
    fn new(n: usize) -> Self {
        let bits = n.trailing_zeros();
        let mut rev = vec![0u32; n];
        if bits > 0 {
            for (i, slot) in rev.iter_mut().enumerate() {
                *slot = (i as u32).reverse_bits() >> (32 - bits);
            }
        }
        let mut cos = vec![0.0f32; n / 2];
        let mut sin = vec![0.0f32; n / 2];
        for k in 0..n / 2 {
            let angle = std::f32::consts::TAU * k as f32 / n as f32;
            cos[k] = angle.cos();
            sin[k] = angle.sin();
        }
        Self { n, rev, cos, sin }
    }

    fn transform(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        let n = self.n;
        for (i, &reversed) in self.rev.iter().enumerate() {
            let j = reversed as usize;
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            for start in (0..n).step_by(len) {
                for j in 0..half {
                    let k = j * step;
                    let (wr, wi) = if inverse {
                        (self.cos[k], self.sin[k])
                    } else {
                        (self.cos[k], -self.sin[k])
                    };
                    let a = start + j;
                    let b = a + half;
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len <<= 1;
        }
        if inverse {
            let scale = 1.0 / n as f32;
            for value in re.iter_mut() {
                *value *= scale;
            }
            for value in im.iter_mut() {
                *value *= scale;
            }
        }
    }
}

/// Streaming time-stretcher from stereo interleaved PCM at a fixed rate to the
/// same rate at a different playback speed.
pub struct TimeStretch {
    rate: u32,
    hop: usize,
    window: usize,
    fft_size: usize,
    bins: usize,
    /// Periodic Hann analysis/synthesis window of `window` frames.
    hann: Vec<f32>,
    /// Exact inverse overlap-add sum of `hann²` over the overlapping frames,
    /// indexed by output position modulo `hop`.
    norm: Vec<f32>,
    fft: Fft,
    /// Requested speed (what `speed()` reports and duration accounting uses).
    target_speed: f32,
    /// Internal speed ramped toward `target_speed` so live changes are smooth.
    current_speed: f32,
    /// `false` while input passes through bit-for-bit (1x). A live change back
    /// to 1x crossfades to the input and returns here.
    active: bool,
    finished: bool,
    eof: bool,
    input: Vec<Frame>,
    /// The first window of input, crossfaded into the first frames of output.
    lead: Vec<Frame>,
    /// Absolute input frame index of `input[0]`.
    base: u64,
    /// Total input frames received so far.
    total_in: u64,
    /// Nominal analysis position for the next frame, in input frames.
    nominal: f64,
    /// Analysis position chosen for the previous frame.
    previous: Option<u64>,
    /// Synthesis frame start (in output frames) of the next frame.
    synth_pos: u64,
    /// Overlap-add accumulator for the next window's worth of output.
    ola: Vec<Stereo>,
    /// Finalized interleaved output held back so the stream end can be trimmed
    /// and faded, and so the first frames can be normalized.
    out_carry: Vec<f32>,
    /// Expected total output frames for the input consumed so far.
    target_out: f64,
    /// Output frames returned to the caller so far.
    emitted_out: u64,
    /// Spectra of the previous analysis frame, per channel.
    prev_re_l: Vec<f32>,
    prev_im_l: Vec<f32>,
    prev_re_r: Vec<f32>,
    prev_im_r: Vec<f32>,
    /// Per-bin rotation (a unit complex number) applied to the analysis
    /// spectrum of both channels to get the synthesis spectrum.
    rot_re: Vec<f32>,
    rot_im: Vec<f32>,
    next_re: Vec<f32>,
    next_im: Vec<f32>,
    /// Scratch buffers for one frame, and for the frame one hop before it.
    windowed_l: Vec<f32>,
    windowed_r: Vec<f32>,
    re_l: Vec<f32>,
    im_l: Vec<f32>,
    re_r: Vec<f32>,
    im_r: Vec<f32>,
    back_re_l: Vec<f32>,
    back_im_l: Vec<f32>,
    back_re_r: Vec<f32>,
    back_im_r: Vec<f32>,
    /// Per-bin power of both channels together.
    power: Vec<f32>,
    /// Per-bin peak region start/end for identity phase locking.
    peak_lo: Vec<usize>,
    peak_hi: Vec<usize>,
    peak_of: Vec<usize>,
    peaks: Vec<usize>,
    fast_energy: f32,
    slow_energy: f32,
    alpha_fast: f32,
    alpha_slow: f32,
    onset_hold: usize,
    onset_hold_samples: usize,
    onset_warmup_samples: u64,
    previous_l: f32,
    previous_r: f32,
    /// Detected transient positions (absolute input frame), kept until they
    /// fall out of the input window.
    onsets: Vec<u64>,
    /// Whether the current track is spoken.
    speech: bool,
    /// Present while a spoken track is being handled.
    wsola: Option<Wsola>,
}

impl TimeStretch {
    /// Creates a stretcher for `rate` Hz output at `speed` (clamped to 0.5–2).
    pub fn new(rate: u32, speed: f32) -> Self {
        let mut stretch = Self {
            rate: 1,
            hop: 1,
            window: 1,
            fft_size: 1,
            bins: 1,
            hann: Vec::new(),
            norm: Vec::new(),
            fft: Fft::new(1),
            target_speed: DEFAULT_PLAYBACK_SPEED,
            current_speed: DEFAULT_PLAYBACK_SPEED,
            active: false,
            finished: false,
            eof: false,
            input: Vec::new(),
            lead: Vec::new(),
            base: 0,
            total_in: 0,
            nominal: 0.0,
            previous: None,
            synth_pos: 0,
            ola: Vec::new(),
            out_carry: Vec::new(),
            target_out: 0.0,
            emitted_out: 0,
            prev_re_l: Vec::new(),
            prev_im_l: Vec::new(),
            prev_re_r: Vec::new(),
            prev_im_r: Vec::new(),
            rot_re: Vec::new(),
            rot_im: Vec::new(),
            next_re: Vec::new(),
            next_im: Vec::new(),
            windowed_l: Vec::new(),
            windowed_r: Vec::new(),
            re_l: Vec::new(),
            im_l: Vec::new(),
            re_r: Vec::new(),
            im_r: Vec::new(),
            back_re_l: Vec::new(),
            back_im_l: Vec::new(),
            back_re_r: Vec::new(),
            back_im_r: Vec::new(),
            power: Vec::new(),
            peak_lo: Vec::new(),
            peak_hi: Vec::new(),
            peak_of: Vec::new(),
            peaks: Vec::new(),
            fast_energy: 0.0,
            slow_energy: 0.0,
            alpha_fast: 0.0,
            alpha_slow: 0.0,
            onset_hold: 0,
            onset_hold_samples: 1,
            onset_warmup_samples: 1,
            previous_l: 0.0,
            previous_r: 0.0,
            onsets: Vec::new(),
            speech: false,
            wsola: None,
        };
        stretch.reset(rate, speed);
        stretch
    }

    /// Resets for a new stream (or after a seek / device-rate change).
    pub fn reset(&mut self, rate: u32, speed: f32) {
        let rate = rate.clamp(8_000, 384_000);
        self.rate = rate;
        self.hop = ((rate as f32 * HOP_SECONDS).round() as usize).max(1);
        self.window = self.hop * WINDOW_HOPS;
        self.fft_size = self.window.next_power_of_two();
        self.bins = self.fft_size / 2 + 1;
        self.fft = Fft::new(self.fft_size);
        self.hann = (0..self.window)
            .map(|n| {
                let angle = std::f32::consts::PI * n as f32 / self.window as f32;
                angle.sin().powi(2)
            })
            .collect();
        self.norm = (0..self.hop)
            .map(|r| {
                let mut sum = 0.0f32;
                for k in 0..WINDOW_HOPS {
                    let w = self.hann[(r + k * self.hop).min(self.window - 1)];
                    sum += w * w;
                }
                1.0 / sum.max(1e-6)
            })
            .collect();
        self.alpha_fast = 1.0 - (-1.0 / (rate as f32 * ONSET_FAST_SECONDS).max(1.0)).exp();
        self.alpha_slow = 1.0 - (-1.0 / (rate as f32 * ONSET_SLOW_SECONDS).max(1.0)).exp();
        self.onset_hold_samples = ((rate as f32 * ONSET_HOLD_SECONDS) as usize).max(1);
        self.onset_warmup_samples = ((rate as f32 * ONSET_WARMUP_SECONDS) as u64).max(1);
        self.target_speed = clamp_playback_speed(speed);
        self.current_speed = self.target_speed;
        self.active = (self.target_speed - DEFAULT_PLAYBACK_SPEED).abs() > 1e-6;
        self.finished = false;
        self.eof = false;
        self.power = vec![0.0; self.bins];
        self.next_re = vec![0.0; self.bins];
        self.next_im = vec![0.0; self.bins];
        self.rot_im = vec![0.0; self.bins];
        self.rot_re = vec![1.0; self.bins];
        self.prev_re_l = vec![0.0; self.fft_size];
        self.prev_im_l = vec![0.0; self.fft_size];
        self.prev_re_r = vec![0.0; self.fft_size];
        self.prev_im_r = vec![0.0; self.fft_size];
        self.windowed_l = vec![0.0; self.fft_size];
        self.windowed_r = vec![0.0; self.fft_size];
        self.re_l = vec![0.0; self.fft_size];
        self.im_l = vec![0.0; self.fft_size];
        self.re_r = vec![0.0; self.fft_size];
        self.im_r = vec![0.0; self.fft_size];
        self.back_re_l = vec![0.0; self.fft_size];
        self.back_im_l = vec![0.0; self.fft_size];
        self.back_re_r = vec![0.0; self.fft_size];
        self.back_im_r = vec![0.0; self.fft_size];
        self.peak_lo = vec![0; self.bins];
        self.peak_hi = vec![0; self.bins];
        self.peak_of = vec![usize::MAX; self.bins];
        self.peaks = Vec::new();
        self.reset_stream();
        self.wsola = self.speech.then(|| Wsola::new(rate, self.target_speed));
    }

    /// Says whether the track being fed is spoken. Takes effect at once while
    /// input passes through or none has been fed, otherwise at the next start.
    pub fn set_speech(&mut self, speech: bool) {
        self.speech = speech;
        if speech == self.wsola.is_some() {
            return;
        }
        let unfed = self.wsola.as_ref().map_or(self.total_in == 0, Wsola::is_unfed);
        if self.is_bypass() || unfed {
            self.reset(self.rate, self.speed());
        }
    }

    fn reset_stream(&mut self) {
        self.input.clear();
        self.lead.clear();
        self.base = 0;
        self.total_in = 0;
        self.nominal = 0.0;
        self.previous = None;
        self.synth_pos = 0;
        self.ola.clear();
        self.ola.resize(self.window, Stereo::default());
        self.out_carry.clear();
        self.target_out = 0.0;
        self.emitted_out = 0;
        self.fast_energy = 0.0;
        self.slow_energy = 0.0;
        self.onset_hold = 0;
        self.previous_l = 0.0;
        self.previous_r = 0.0;
        self.onsets.clear();
        self.rot_re.fill(1.0);
        self.rot_im.fill(0.0);
    }

    /// The speed currently applied.
    pub fn speed(&self) -> f32 {
        if let Some(wsola) = &self.wsola {
            return wsola.speed();
        }
        self.target_speed
    }

    /// `true` while input is passed through unchanged (1x, nothing buffered).
    pub fn is_bypass(&self) -> bool {
        if let Some(wsola) = &self.wsola {
            return wsola.is_bypass();
        }
        !self.active
    }

    /// Changes the speed live. Audio already buffered is kept and continues
    /// under the new tempo from the next frame on.
    pub fn set_speed(&mut self, speed: f32) {
        if let Some(wsola) = &mut self.wsola {
            wsola.set_speed(speed);
            return;
        }
        let speed = clamp_playback_speed(speed);
        if (speed - self.target_speed).abs() < 1e-6 {
            return;
        }
        let was_bypass = !self.active;
        self.target_speed = speed;
        if was_bypass && (speed - DEFAULT_PLAYBACK_SPEED).abs() > 1e-6 {
            self.active = true;
            self.finished = false;
            self.eof = false;
            self.current_speed = speed;
            self.reset_stream();
        }
    }

    /// Processes interleaved stereo samples at the output rate.
    pub fn process(&mut self, samples: Vec<f32>) -> Vec<f32> {
        if let Some(wsola) = &mut self.wsola {
            return wsola.process(samples);
        }
        if !self.active {
            return samples;
        }
        if self.finished || self.eof {
            return Vec::new();
        }
        let frames = samples.len() / 2;
        self.target_out += frames as f64 / f64::from(self.target_speed);
        self.input.reserve(frames);
        let first_abs = self.total_in;
        for (offset, pair) in samples.chunks_exact(2).enumerate() {
            let left = clean(pair[0]);
            let right = clean(pair[1]);
            let delta_l = left - self.previous_l;
            let delta_r = right - self.previous_r;
            self.previous_l = left;
            self.previous_r = right;
            let energy = delta_l * delta_l + delta_r * delta_r;
            let position = first_abs + offset as u64;
            self.fast_energy += self.alpha_fast * (energy - self.fast_energy);
            if self.onset_hold == 0
                && position >= self.onset_warmup_samples
                && self.fast_energy > ONSET_RATIO * self.slow_energy + ONSET_FLOOR
            {
                self.onset_hold = self.onset_hold_samples;
                self.onsets.push(position);
            }
            self.slow_energy += self.alpha_slow * (energy - self.slow_energy);
            if self.onset_hold > 0 {
                self.onset_hold -= 1;
            }
            self.input.push(Frame { left, right });
            if position < self.window as u64 {
                self.lead.push(Frame { left, right });
            }
        }
        self.total_in += frames as u64;
        let mut out = Vec::new();
        self.generate(&mut out);
        self.trim();
        out
    }

    /// Emits the remaining audio at the end of the stream (or before a seek).
    pub fn flush(&mut self) -> Vec<f32> {
        if let Some(wsola) = &mut self.wsola {
            return wsola.flush();
        }
        if !self.active || self.finished {
            return Vec::new();
        }
        self.eof = true;
        let mut out = Vec::new();
        if self.total_in > 0 {
            self.generate(&mut out);
            self.finish_ola();
            let wanted = self.target_out.round().max(0.0) as u64;
            let remaining = wanted.saturating_sub(self.emitted_out) as usize;
            let carry_frames = self.out_carry.len() / 2;
            let take = remaining.min(carry_frames);
            out.extend(self.out_carry.drain(..take * 2));
            self.emitted_out += take as u64;
            let out_frames = out.len() / 2;
            let fade = ((self.rate as f32 * FADE_SECONDS) as usize).min(out_frames);
            if fade > 0 {
                let start = out_frames - fade;
                for j in 0..fade {
                    let gain = (fade - 1 - j) as f32 / fade as f32;
                    let index = (start + j) * 2;
                    out[index] *= gain;
                    out[index + 1] *= gain;
                }
            }
        }
        self.finished = true;
        self.input.clear();
        self.ola.clear();
        self.out_carry.clear();
        self.previous = None;
        out
    }

    #[inline]
    fn get(&self, index: u64) -> Frame {
        if index < self.base || index >= self.total_in {
            return Frame::default();
        }
        self.input.get((index - self.base) as usize).copied().unwrap_or_default()
    }

    fn advance_speed(&mut self) {
        let diff = self.target_speed - self.current_speed;
        if diff.abs() <= 1e-4 {
            self.current_speed = self.target_speed;
        } else {
            self.current_speed += diff * SPEED_RAMP;
        }
    }

    fn drain_carry(&mut self, out: &mut Vec<f32>) {
        let hold = self.hop * 2;
        if self.out_carry.len() > hold {
            let drain = self.out_carry.len() - hold;
            out.extend(self.out_carry.drain(..drain));
            self.emitted_out += (drain / 2) as u64;
        }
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
                self.emit_frame(0, true, out);
                self.previous = Some(0);
                self.synth_pos += self.hop as u64;
                self.nominal += self.hop as f64 * f64::from(self.current_speed);
                continue;
            }
            if !self.eof
                && self.target_speed == DEFAULT_PLAYBACK_SPEED
                && self.current_speed == DEFAULT_PLAYBACK_SPEED
            {
                let need = self.nominal.round() as u64 + (self.window + self.hop) as u64;
                if self.total_in >= need {
                    self.return_to_bypass(out);
                }
                break;
            }
            if self.nominal >= self.total_in as f64 {
                break;
            }
            if !self.eof {
                // Extra lookahead for transient locking when compressing:
                // a frame whose synthesis window contains an attack needs the
                // input position `window * (speed - 1)` after nominal.
                let lock_extra = (self.window as f64
                    * (f64::from(self.current_speed) - 1.0).max(0.0))
                .ceil() as u64;
                let need = self.nominal.ceil() as u64 + self.window as u64 + lock_extra;
                if self.total_in < need {
                    break;
                }
            }
            let (analysis, reset) = self.choose_analysis(self.nominal);
            self.emit_frame(analysis, reset, out);
            self.previous = Some(analysis);
            self.synth_pos += self.hop as u64;
            self.advance_speed();
            self.nominal += self.hop as f64 * f64::from(self.current_speed);
        }
    }

    /// Crossfades from the vocoder's remaining overlap to the input itself and
    /// passes the rest of the buffered input through, so that everything after
    /// a return to 1x is bit-exact again.
    fn return_to_bypass(&mut self, out: &mut Vec<f32>) {
        let tail = self.window - self.hop;
        let start = self.aligned_input(tail);
        out.append(&mut self.out_carry);
        // The frames that will now never be emitted are stood in for by the
        // unmodified input, with the weight they would have had.
        for n in 0..tail {
            let raw = self.get(start + n as u64);
            let missing: f32 =
                (0..=n / self.hop).map(|m| self.hann[n - m * self.hop]).map(|w| w * w).sum();
            let norm = self.norm[n % self.hop];
            out.push(clean((self.ola[n].left + raw.left * missing) * norm));
            out.push(clean((self.ola[n].right + raw.right * missing) * norm));
        }
        for index in start + tail as u64..self.total_in {
            let raw = self.get(index);
            out.push(raw.left);
            out.push(raw.right);
        }
        self.active = false;
        self.reset_stream();
    }

    /// The input position within one hop of the nominal one whose waveform
    /// best matches the vocoder's remaining overlap, so that crossfading the
    /// two does not cancel.
    fn aligned_input(&self, length: usize) -> u64 {
        let nominal = self.nominal.round() as i64;
        let hop = self.hop as i64;
        let score = |start: i64| -> f32 {
            let (mut dot, mut energy) = (0.0f32, 0.0f32);
            for (n, wanted) in self.ola.iter().take(length).enumerate() {
                let raw = self.get(start as u64 + n as u64);
                dot += wanted.left * raw.left + wanted.right * raw.right;
                energy += raw.left * raw.left + raw.right * raw.right;
            }
            dot / (energy.sqrt() + 1e-12)
        };
        // Outwards from the nominal position, which wins ties (silence).
        let mut best = (nominal, score(nominal));
        for offset in 1..=hop {
            for start in [nominal - offset, nominal + offset] {
                if start >= self.base as i64 {
                    let value = score(start);
                    if value > best.1 {
                        best = (start, value);
                    }
                }
            }
        }
        best.0 as u64
    }

    /// Chooses the analysis position for the next frame and whether its
    /// synthesis phase must be reset to the analysis phase (transient).
    fn choose_analysis(&mut self, nominal: f64) -> (u64, bool) {
        let nominal_i = nominal.round().max(0.0) as i64;
        let max_start = if self.eof {
            self.total_in as i64
        } else {
            (self.total_in as i64 - self.window as i64).max(0)
        };
        let nominal_clamped = nominal_i.clamp(0, max_start.max(0)) as u64;
        // Transient locking. A transient at input position `p` would otherwise
        // land at a different output time in each overlapping frame (at
        // `S + p - A`), smearing the attack. Its nominal output time is
        // `T = S + (p - nominal) / speed`, measured from the current frame so
        // it stays right after live speed changes. For every frame whose
        // nominal analysis window contains `p`, or whose synthesis window
        // contains `T`, choose `A = S + p - T` so the attack sits at the same
        // offset in the analysis and synthesis windows. Frames whose analysis
        // window then contains the attack also reset the synthesis phase to the
        // analysis phase; all such frames place the attack at `T` with Hann²
        // weights that sum to 1, so it is sharp and on time at any speed. The
        // nominal timeline is unchanged, so duration stays exact.
        if !self.onsets.is_empty() && self.current_speed > 0.0 {
            let speed = f64::from(self.current_speed);
            let synth = self.synth_pos as f64;
            let window = self.window as f64;
            for &pos in &self.onsets {
                let p = pos as f64;
                let out_time = synth + (p - nominal) / speed;
                let in_synth = out_time >= synth && out_time < synth + window;
                let in_analysis = p >= nominal && p < nominal + window;
                if !in_synth && !in_analysis {
                    continue;
                }
                let analysis = (synth + p - out_time).round() as i64;
                if analysis < self.base as i64 {
                    continue;
                }
                if !self.eof && analysis + self.window as i64 > self.total_in as i64 {
                    continue;
                }
                // Reset phase only when the attack actually falls inside this
                // frame's analysis window; frames only shifted to exclude it
                // keep their phase continuity.
                let reset = p >= analysis as f64 && p < analysis as f64 + window;
                return (analysis as u64, reset);
            }
        }
        (nominal_clamped, false)
    }

    /// Windows and transforms the stereo frame starting at input position
    /// `start`, which may lie before the stream (silence there).
    fn spectrum(&mut self, start: i64) {
        for n in 0..self.window {
            let position = start + n as i64;
            let frame = if position < 0 { Frame::default() } else { self.get(position as u64) };
            let w = self.hann[n];
            self.windowed_l[n] = clean(frame.left * w);
            self.windowed_r[n] = clean(frame.right * w);
        }
        self.windowed_l[self.window..].fill(0.0);
        self.windowed_r[self.window..].fill(0.0);
        self.re_l.copy_from_slice(&self.windowed_l);
        self.im_l.fill(0.0);
        self.re_r.copy_from_slice(&self.windowed_r);
        self.im_r.fill(0.0);
        self.fft.transform(&mut self.re_l, &mut self.im_l, false);
        self.fft.transform(&mut self.re_r, &mut self.im_r, false);
    }

    /// Analyses the frame at `analysis`, rotates its phases to continue the
    /// output and overlap-adds it.
    ///
    /// The output continues coherently when a bin advances, from one output
    /// frame to the next, exactly as much as the input does over one synthesis
    /// hop. That advance is measured directly, against a second frame one hop
    /// before `analysis`, so it does not depend on how far the analysis
    /// position moved. Each spectral peak's rotation is applied to every bin
    /// around it in both channels (identity phase locking), which keeps the
    /// phase relations between neighbouring bins and between left and right
    /// exactly as in the input.
    fn emit_frame(&mut self, analysis: u64, reset_phase: bool, out: &mut Vec<f32>) {
        let window = self.window;
        let fft_size = self.fft_size;
        let bins = self.bins;
        let first = self.previous.is_none();
        if !first {
            self.spectrum(analysis as i64 - self.hop as i64);
            std::mem::swap(&mut self.re_l, &mut self.back_re_l);
            std::mem::swap(&mut self.im_l, &mut self.back_im_l);
            std::mem::swap(&mut self.re_r, &mut self.back_re_r);
            std::mem::swap(&mut self.im_r, &mut self.back_im_r);
        }
        self.spectrum(analysis as i64);
        let hop = self.hop;
        for m in 0..bins {
            self.power[m] = self.re_l[m] * self.re_l[m]
                + self.im_l[m] * self.im_l[m]
                + self.re_r[m] * self.re_r[m]
                + self.im_r[m] * self.im_r[m];
        }
        // Find spectral peaks on the combined magnitude and their regions of
        // influence (midpoints between neighbouring peaks).
        self.peaks.clear();
        for m in 1..bins.saturating_sub(1) {
            let power = self.power[m];
            if power > 1e-14 && power >= self.power[m - 1] && power > self.power[m + 1] {
                self.peaks.push(m);
            }
        }
        let peak_count = self.peaks.len();
        for p_index in 0..peak_count {
            let peak = self.peaks[p_index];
            let lo = if p_index == 0 { 0 } else { (self.peaks[p_index - 1] + peak) / 2 + 1 };
            let hi = if p_index + 1 == peak_count {
                bins - 1
            } else {
                (peak + self.peaks[p_index + 1]) / 2
            };
            self.peak_lo[p_index] = lo;
            self.peak_hi[p_index] = hi;
        }
        self.peak_of.fill(usize::MAX);
        for p_index in 0..peak_count {
            let lo = self.peak_lo[p_index];
            let hi = self.peak_hi[p_index];
            for slot in &mut self.peak_of[lo..=hi] {
                *slot = p_index;
            }
        }
        // One rotation per peak region.
        self.next_re.fill(1.0);
        self.next_im.fill(0.0);
        for p_index in 0..peak_count {
            let m = self.peaks[p_index];
            // A peak that rose sharply within one hop at a detected transient
            // is the attack itself: it keeps the input's phases. Steady peaks
            // carry on, so the sound under an attack does not cancel.
            let attack = reset_phase && {
                let before = self.back_re_l[m] * self.back_re_l[m]
                    + self.back_im_l[m] * self.back_im_l[m]
                    + self.back_re_r[m] * self.back_re_r[m]
                    + self.back_im_r[m] * self.back_im_r[m];
                self.power[m] > ATTACK_RISE * before
            };
            if first || attack {
                continue;
            }
            // Phase of the previous frame minus phase one hop before this
            // frame, both channels weighted by their level.
            let (pl, ql) = (self.prev_re_l[m], self.prev_im_l[m]);
            let (pr, qr) = (self.prev_re_r[m], self.prev_im_r[m]);
            let (bl, cl) = (self.back_re_l[m], self.back_im_l[m]);
            let (br, cr) = (self.back_re_r[m], self.back_im_r[m]);
            let x = pl * bl + ql * cl + pr * br + qr * cr;
            let y = ql * bl - pl * cl + qr * br - pr * cr;
            let length = x.hypot(y);
            let (x, y) = if length > 1e-20 { (x / length, y / length) } else { (1.0, 0.0) };
            let re = self.rot_re[m] * x - self.rot_im[m] * y;
            let im = self.rot_re[m] * y + self.rot_im[m] * x;
            let scale = 1.0 / re.hypot(im).max(1e-20);
            let lo = self.peak_lo[p_index];
            let hi = self.peak_hi[p_index];
            self.next_re[lo..=hi].fill(re * scale);
            self.next_im[lo..=hi].fill(im * scale);
        }
        std::mem::swap(&mut self.rot_re, &mut self.next_re);
        std::mem::swap(&mut self.rot_im, &mut self.next_im);
        // Remember this frame's spectrum for the next one.
        self.prev_re_l.copy_from_slice(&self.re_l);
        self.prev_im_l.copy_from_slice(&self.im_l);
        self.prev_re_r.copy_from_slice(&self.re_r);
        self.prev_im_r.copy_from_slice(&self.im_r);
        // Rotate into the synthesis spectra (conjugate symmetric).
        for m in 1..bins.saturating_sub(1) {
            let (c, d) = (self.rot_re[m], self.rot_im[m]);
            let mirror = fft_size - m;
            for (re, im) in [(&mut self.re_l, &mut self.im_l), (&mut self.re_r, &mut self.im_r)] {
                let (a, b) = (re[m], im[m]);
                re[m] = a * c - b * d;
                im[m] = a * d + b * c;
                re[mirror] = re[m];
                im[mirror] = -im[m];
            }
        }
        self.fft.transform(&mut self.re_l, &mut self.im_l, true);
        self.fft.transform(&mut self.re_r, &mut self.im_r, true);
        // Synthesis window and overlap-add.
        for n in 0..window {
            let w = self.hann[n];
            self.ola[n].left += clean(self.re_l[n] * w);
            self.ola[n].right += clean(self.re_r[n] * w);
        }
        // The first `hop` samples are now final (frame starts are multiples
        // of the synthesis hop, so the COLA normalization repeats each hop).
        for i in 0..hop {
            let norm = self.norm[i];
            let mut frame = self.ola[i];
            // The stream's first samples have no earlier frames: the input
            // itself takes their weight, so the output starts on the input
            // without a fade up from silence.
            let position = self.synth_pos as usize + i;
            if position < window - hop {
                let missing: f32 = (position + hop..window)
                    .step_by(hop)
                    .map(|n| self.hann[n] * self.hann[n])
                    .sum();
                let raw = self.lead.get(position).copied().unwrap_or_default();
                frame.left += raw.left * missing;
                frame.right += raw.right * missing;
            }
            self.out_carry.push(clean(frame.left * norm));
            self.out_carry.push(clean(frame.right * norm));
        }
        self.ola.copy_within(hop..window, 0);
        for slot in &mut self.ola[window - hop..window] {
            *slot = Stereo::default();
        }
        self.drain_carry(out);
    }

    /// Flushes the remaining overlap-add accumulator at end of stream. Later
    /// samples in the tail have fewer overlapping frames than steady state,
    /// so the same normalization naturally fades them out; the flush also
    /// applies a short end fade and trims to the exact duration.
    fn finish_ola(&mut self) {
        let hop = self.hop;
        let window = self.window;
        for i in 0..window {
            let norm = self.norm[i % hop];
            let frame = self.ola[i];
            self.out_carry.push(clean(frame.left * norm));
            self.out_carry.push(clean(frame.right * norm));
        }
        self.ola.fill(Stereo::default());
    }

    /// Drops input that no longer affects the next frame.
    fn trim(&mut self) {
        let Some(previous) = self.previous else { return };
        // Transient locking (and the return to 1x) may read up to a window
        // behind the nominal position.
        let keep_from = (previous + self.hop as u64)
            .min((self.nominal as u64).saturating_sub((self.window + self.hop) as u64));
        if keep_from > self.base {
            let drop = (keep_from - self.base).min(self.input.len() as u64) as usize;
            self.input.drain(..drop);
            self.base += drop as u64;
        }
        let window = self.window as u64;
        let base = self.base;
        self.onsets.retain(|&pos| pos + window > base);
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

    // ---- Objective quality fixtures and metrics ----

    /// Simple 2-pole resonator used to shape formants.
    fn resonate(input: &[f32], hz: f32, q: f32) -> Vec<f32> {
        let w0 = std::f32::consts::TAU * hz / RATE as f32;
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b0 = alpha / a0;
        let b2 = -alpha / a0;
        let a1 = -2.0 * w0.cos() / a0;
        let a2 = (1.0 - alpha) / a0;
        let mut z1 = 0.0f32;
        let mut z2 = 0.0f32;
        input
            .iter()
            .map(|&x| {
                let y = b0 * x + z1;
                z1 = -a1 * y + z2;
                z2 = b2 * x - a2 * y;
                y
            })
            .collect()
    }

    /// Speech-like sustained vowel: glottal pulse train at `f0` shaped by three
    /// formants. Period starts are exact (1/f0 spacing).
    fn vowel(f0: f32, seconds: f32) -> Vec<f32> {
        let frames = (seconds * RATE as f32) as usize;
        let period = RATE as f32 / f0;
        let mut pulses = vec![0.0f32; frames];
        let mut next = 0.0f32;
        while (next as usize) < frames {
            // A short glottal pulse (decaying exponential, ~2 ms).
            let start = next.round() as usize;
            let len = (0.004 * RATE as f32) as usize;
            for j in 0..len {
                if start + j < frames {
                    let t = j as f32 / RATE as f32;
                    pulses[start + j] += 0.8 * (-t / 0.0008).exp();
                }
            }
            next += period;
        }
        let mut shaped = resonate(&pulses, 700.0, 6.0);
        shaped = resonate(&shaped, 1220.0, 8.0);
        shaped = resonate(&shaped, 2600.0, 10.0);
        let peak = shaped.iter().fold(0.0f32, |m, v| m.max(v.abs())).max(1e-6);
        shaped.iter().map(|v| 0.35 * v / peak).collect()
    }

    /// Multi-harmonic chord with piano-like exponential decay per partial.
    fn chord(freqs: &[f32], seconds: f32) -> Vec<f32> {
        let frames = (seconds * RATE as f32) as usize;
        let mut out = vec![0.0f32; frames];
        for &freq in freqs {
            for h in 1..=5 {
                let partial = freq * h as f32;
                if partial > 6_000.0 {
                    break;
                }
                let amp = 0.12 / h as f32;
                let decay = 1.5 + 0.6 * h as f32;
                for (i, sample) in out.iter_mut().enumerate() {
                    let t = i as f32 / RATE as f32;
                    *sample +=
                        amp * (-t * decay).exp() * (std::f32::consts::TAU * partial * t).sin();
                }
            }
        }
        out
    }

    /// A sustained multi-harmonic note with a slow 4 Hz amplitude envelope
    /// (speech/music-like non-static level).
    fn sustained_tone(freqs: &[f32], seconds: f32) -> Vec<f32> {
        let frames = (seconds * RATE as f32) as usize;
        (0..frames)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let env = 0.75 + 0.25 * (std::f32::consts::TAU * 4.0 * t).sin();
                freqs
                    .iter()
                    .enumerate()
                    .map(|(n, &f)| {
                        let mut v = 0.0;
                        for h in 1..=4 {
                            v += (0.11 / h as f32)
                                * (std::f32::consts::TAU * f * h as f32 * t + 0.3 * (n + h) as f32)
                                    .sin();
                        }
                        v
                    })
                    .sum::<f32>()
                    * env
            })
            .collect()
    }

    fn stereo(mono: Vec<f32>) -> Vec<f32> {
        mono.into_iter().flat_map(|v| [v, v]).collect()
    }

    /// Average normalized autocorrelation at the best pitch lag in `min_hz..max_hz`
    /// and the estimated pitch, over 60 ms Hann-weighted frames.
    fn pitch_and_periodicity(samples: &[f32], min_hz: f32, max_hz: f32) -> (f32, f32) {
        let window = (0.060 * RATE as f32) as usize;
        let hop = (0.030 * RATE as f32) as usize;
        let min_lag = (RATE as f32 / max_hz).floor() as usize;
        let max_lag = (RATE as f32 / min_hz).ceil() as usize;
        let mut pitches = Vec::new();
        let mut periodicity = Vec::new();
        let mut start = (0.10 * RATE as f32) as usize;
        while start + window + max_lag < samples.len() {
            let frame = &samples[start..start + window];
            let energy: f32 = frame.iter().map(|v| v * v).sum();
            if energy > 1e-6 {
                let mut best_lag = min_lag;
                let mut best = f32::NEG_INFINITY;
                let mut scores = Vec::with_capacity(max_lag - min_lag + 1);
                for lag in min_lag..=max_lag {
                    let mut dot = 0.0f32;
                    let mut a = 0.0f32;
                    let mut b = 0.0f32;
                    for i in 0..window - lag {
                        let x = frame[i];
                        let y = frame[i + lag];
                        dot += x * y;
                        a += x * x;
                        b += y * y;
                    }
                    let score = dot / ((a * b).sqrt() + 1e-12);
                    scores.push(score);
                    if score > best {
                        best = score;
                        best_lag = lag;
                    }
                }
                // Prefer the shortest lag that is nearly as periodic as the
                // best (avoids octave-down errors on strongly periodic tones).
                for (index, &score) in scores.iter().enumerate() {
                    if score >= best - 0.02 {
                        best_lag = min_lag + index;
                        break;
                    }
                }
                // Parabolic interpolation around the peak lag.
                let index = best_lag - min_lag;
                let mut refined = best_lag as f32;
                if index > 0 && index + 1 < scores.len() {
                    let (l, m, r) = (scores[index - 1], scores[index], scores[index + 1]);
                    let denom = l - 2.0 * m + r;
                    if denom.abs() > 1e-9 {
                        refined += 0.5 * (l - r) / denom;
                    }
                }
                pitches.push(RATE as f32 / refined);
                periodicity.push(best);
            }
            start += hop;
        }
        pitches.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median = pitches[pitches.len() / 2];
        let mean_periodicity = periodicity.iter().sum::<f32>() / periodicity.len().max(1) as f32;
        (median, mean_periodicity)
    }

    /// RMS envelope in `window`-frame blocks with 50% overlap.
    fn rms_series(samples: &[f32], window: usize) -> Vec<f32> {
        let hop = (window / 2).max(1);
        let mut out = Vec::new();
        let mut start = 0;
        while start + window <= samples.len() {
            let chunk = &samples[start..start + window];
            let rms = (chunk.iter().map(|v| v * v).sum::<f32>() / window as f32).sqrt();
            out.push(rms);
            start += hop;
        }
        out
    }

    /// Fraction of total Hann-windowed energy captured by sinusoids at the
    /// given partial frequencies (1 - residual/total). Misaligned overlap-add
    /// produces sidebands around partials, lowering this "harmonic purity".
    fn harmonic_purity(samples: &[f32], partials: &[f32]) -> f32 {
        let n = samples.len();
        if n < 64 {
            return 0.0;
        }
        let mut windowed = Vec::with_capacity(n);
        for (i, &sample) in samples.iter().enumerate() {
            let w = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (n - 1) as f32).cos();
            windowed.push(sample * w);
        }
        let total: f32 = windowed.iter().map(|v| v * v).sum();
        if total < 1e-9 {
            return 0.0;
        }
        let mut captured = 0.0f32;
        for &freq in partials {
            let mut c = 0.0f64;
            let mut s = 0.0f64;
            let mut cc = 0.0f64;
            let mut ss = 0.0f64;
            for (i, &value) in windowed.iter().enumerate() {
                let w = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (n - 1) as f32).cos();
                let angle = std::f64::consts::TAU * f64::from(freq) * i as f64 / f64::from(RATE);
                let cos = angle.cos() * f64::from(w);
                let sin = angle.sin() * f64::from(w);
                let value = f64::from(value);
                c += value * cos;
                s += value * sin;
                cc += cos * cos;
                ss += sin * sin;
            }
            // Projection energy onto the windowed cos/sin basis of this partial.
            let pc = (c / cc.max(1e-9)) * c;
            let ps = (s / ss.max(1e-9)) * s;
            captured += (pc + ps) as f32;
        }
        (captured / total).clamp(0.0, 1.0)
    }

    fn click_train(seconds: f32, times: &[f32], background: f32) -> Vec<f32> {
        let frames = (seconds * RATE as f32) as usize;
        let mut out: Vec<f32> = (0..frames)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                background * (std::f32::consts::TAU * 220.0 * t).sin()
            })
            .collect();
        let len = (0.003 * RATE as f32) as usize;
        for &time in times {
            let start = (time * RATE as f32) as usize;
            for j in 0..len {
                if start + j < frames {
                    let w = 0.5 - 0.5 * (std::f32::consts::TAU * j as f32 / (len - 1) as f32).cos();
                    out[start + j] +=
                        0.9 * w * (std::f32::consts::TAU * 1800.0 * j as f32 / RATE as f32).sin();
                }
            }
        }
        out
    }

    /// Find click peaks (local maxima above 0.3 separated by >= 20 ms) and
    /// measure the energy spread (5%-95% cumulative energy width) around each.
    fn transient_peaks(samples: &[f32], threshold: f32) -> Vec<(usize, f32)> {
        let mut peaks: Vec<(usize, f32)> = Vec::new();
        for (i, &v) in samples.iter().enumerate() {
            if v.abs() > threshold {
                if let Some(last) = peaks.last_mut() {
                    if i - last.0 < (0.020 * RATE as f32) as usize {
                        if v.abs() > last.1.abs() {
                            *last = (i, v);
                        }
                        continue;
                    }
                }
                peaks.push((i, v));
            }
        }
        peaks
    }

    fn transient_spread_ms(samples: &[f32], peak: usize, half_window_ms: f32) -> f32 {
        let half = (half_window_ms * RATE as f32 / 1000.0) as usize;
        let start = peak.saturating_sub(half);
        let end = (peak + half).min(samples.len());
        let block = (0.0005 * RATE as f32) as usize;
        let mut energies = Vec::new();
        let mut t = start;
        while t + block <= end {
            let energy: f32 = samples[t..t + block].iter().map(|v| v * v).sum();
            energies.push(energy);
            t += block;
        }
        let total: f32 = energies.iter().sum();
        if total <= 1e-12 {
            return 0.0;
        }
        let mut cumulative = 0.0f32;
        let mut low = 0.0f32;
        let mut high = 0.0f32;
        for (i, &energy) in energies.iter().enumerate() {
            cumulative += energy;
            let frac = cumulative / total;
            if low == 0.0 && frac >= 0.05 {
                low = i as f32 * 0.5;
            }
            if frac >= 0.95 {
                high = i as f32 * 0.5;
                break;
            }
        }
        high - low
    }

    #[test]
    fn speech_vowel_pitch_level_and_phasiness() {
        for f0 in [80.0, 120.0, 220.0] {
            let input = stereo(vowel(f0, 1.2));
            for speed in [0.5, 0.75, 1.25, 1.5, 2.0] {
                let out = run(speed, &input);
                let mono = left(&out);
                let margin = (0.10 * RATE as f32) as usize;
                let middle = &mono[margin..mono.len().saturating_sub(margin)];
                let (pitch, periodicity) = pitch_and_periodicity(middle, 55.0, 300.0);
                let rms = rms_series(middle, (0.040 * RATE as f32) as usize);
                let min = rms.iter().copied().fold(f32::MAX, f32::min);
                let max = rms.iter().copied().fold(0.0f32, f32::max);
                let mut partials = Vec::new();
                let mut h = 1;
                while f0 * (h as f32) < 5000.0 {
                    partials.push(f0 * h as f32);
                    h += 1;
                }
                let purity = harmonic_purity(&middle[..middle.len().min(RATE as usize)], &partials);
                let expected_rms =
                    (middle.iter().map(|v| v * v).sum::<f32>() / middle.len().max(1) as f32).sqrt();
                let source = left(&input);
                let source_rms = rms_series(&source, (0.040 * RATE as f32) as usize);
                let source_min = source_rms.iter().copied().fold(f32::MAX, f32::min);
                let source_max = source_rms.iter().copied().fold(0.0f32, f32::max);
                let source_ratio = source_max / source_min.max(1e-6);
                println!(
                    "vowel f0={f0} {speed}x: pitch {pitch:.1} (err {:.2}%), periodicity {periodicity:.3}, rms ratio {:.3} (source {source_ratio:.3}), purity {purity:.3}",
                    (pitch - f0).abs() / f0 * 100.0,
                    max / min.max(1e-6)
                );
                assert!((pitch - f0).abs() / f0 < 0.03, "f0 {f0} {speed}x pitch {pitch}");
                assert!(periodicity > 0.90, "f0 {f0} {speed}x periodicity {periodicity}");
                assert!(
                    max / min.max(1e-6) < source_ratio * 1.15 + 0.05,
                    "f0 {f0} {speed}x rms {min}..{max} vs source {source_ratio}"
                );
                assert!(purity > 0.90, "f0 {f0} {speed}x purity {purity}");
                assert!(expected_rms > 0.05);
            }
        }
    }

    #[test]
    fn music_chords_keep_harmonic_structure_and_even_level() {
        // A minor triad, not an integer multiple of one pitch.
        let freqs = [220.0, 261.63, 329.63];
        let input = stereo(sustained_tone(&freqs, 1.2));
        let mut partials = Vec::new();
        for &f in &freqs {
            for h in 1..=4 {
                partials.push(f * h as f32);
            }
        }
        for speed in [0.5, 0.75, 1.25, 1.5, 2.0] {
            let out = run(speed, &input);
            let mono = left(&out);
            let margin = (0.10 * RATE as f32) as usize;
            let middle = &mono[margin..mono.len().saturating_sub(margin)];
            let rms = rms_series(middle, (0.040 * RATE as f32) as usize);
            let min = rms.iter().copied().fold(f32::MAX, f32::min);
            let max = rms.iter().copied().fold(0.0f32, f32::max);
            let purity = harmonic_purity(&middle[..middle.len().min(RATE as usize)], &partials);
            // The 4 Hz envelope is 0.75 + 0.25 sin => RMS varies ~1.15x at most
            // plus tiny processing ripple.
            println!("chord {speed}x: rms ratio {:.3}, purity {purity:.3}", max / min.max(1e-6));
            // The source chord itself beats, so compare the output RMS
            // envelope to the source rather than expecting a flat level.
            let source = left(&input);
            let source_rms = rms_series(&source, (0.040 * RATE as f32) as usize);
            let source_min = source_rms.iter().copied().fold(f32::MAX, f32::min);
            let source_max = source_rms.iter().copied().fold(0.0f32, f32::max);
            let source_ratio = source_max / source_min.max(1e-6);
            println!(
                "chord {speed}x: rms ratio {:.3} (source {source_ratio:.3}), purity {purity:.3}",
                max / min.max(1e-6)
            );
            assert!(
                max / min.max(1e-6) < source_ratio * 1.15 + 0.05,
                "{speed}x chord rms {min}..{max} vs source {source_ratio}"
            );
            assert!(purity > 0.95, "{speed}x chord purity {purity}");
        }
    }

    #[test]
    fn piano_note_decay_is_smooth_without_modulation() {
        let input = stereo(chord(&[261.63], 1.5));
        let mut partials = Vec::new();
        for h in 1..=5 {
            partials.push(261.63 * h as f32);
        }
        for speed in [0.5, 0.75, 1.25, 1.5, 2.0] {
            let out = run(speed, &input);
            let mono = left(&out);
            let margin = (0.05 * RATE as f32) as usize;
            let middle = &mono[margin..mono.len().saturating_sub(margin)];
            let window = (0.030 * RATE as f32) as usize;
            let rms = rms_series(middle, window);
            // Fit log(RMS) to a line: exponential decay should be smooth.
            let n = rms.len() as f32;
            let xs: Vec<f32> = (0..rms.len()).map(|i| i as f32).collect();
            let ys: Vec<f32> = rms.iter().map(|v| (v.max(1e-9)).ln()).collect();
            let mean_x = xs.iter().sum::<f32>() / n;
            let mean_y = ys.iter().sum::<f32>() / n;
            let mut num = 0.0f32;
            let mut den = 0.0f32;
            for i in 0..rms.len() {
                num += (xs[i] - mean_x) * (ys[i] - mean_y);
                den += (xs[i] - mean_x) * (xs[i] - mean_x);
            }
            let slope = num / den.max(1e-9);
            let intercept = mean_y - slope * mean_x;
            let mut worst = 0.0f32;
            for i in 0..rms.len() {
                let residual = (ys[i] - (intercept + slope * xs[i])).abs();
                worst = worst.max(residual);
            }
            let loud = &middle[..middle.len().min((0.35 * RATE as f32) as usize)];
            let purity = harmonic_purity(loud, &partials);
            println!(
                "piano {speed}x: worst log residual {worst:.3} ({:.2} dB), purity {purity:.3}",
                worst * 8.6859
            );
            assert!(worst < 0.10, "{speed}x piano envelope ripple {worst}");
            assert!(purity > 0.95, "{speed}x piano purity {purity}");
        }
    }

    #[test]
    fn transients_stay_sharp_and_land_on_time() {
        let times = [0.15, 0.35, 0.55, 0.75];
        // Pure clicks for the spread measurement, and clicks over a quiet
        // tone for timing (a real transient in a mix).
        let pure = stereo(click_train(1.0, &times, 0.0));
        let mixed = stereo(click_train(1.0, &times, 0.05));
        let source = left(&pure);
        let source_spread = transient_spread_ms(&source, (times[0] * RATE as f32) as usize, 20.0);
        println!("input transient spread {source_spread:.2} ms");
        for speed in [0.5, 0.75, 1.25, 1.5, 2.0] {
            let out = run(speed, &mixed);
            let mono = left(&out);
            let peaks = transient_peaks(&mono, 0.35);
            println!(
                "{speed}x transient peaks: {:?}",
                peaks.iter().map(|(i, _)| *i as f32 / RATE as f32).collect::<Vec<_>>()
            );
            assert_eq!(peaks.len(), times.len(), "{speed}x: peaks {peaks:?}");
            let offset = peaks[0].0 as f32 / RATE as f32 - times[0] / speed;
            for (i, &time) in times.iter().enumerate() {
                let expected = time / speed + offset;
                let got = peaks[i].0 as f32 / RATE as f32;
                assert!(
                    (got - expected).abs() < 0.012,
                    "{speed}x transient {i}: at {got}, expected {expected}"
                );
            }
            let out = run(speed, &pure);
            let mono = left(&out);
            let peaks = transient_peaks(&mono, 0.35);
            assert_eq!(peaks.len(), times.len(), "{speed}x pure: peaks {peaks:?}");
            for (i, &(peak, _)) in peaks.iter().enumerate() {
                let spread = transient_spread_ms(&mono, peak, 20.0);
                println!(
                    "  {speed}x transient {i}: spread {spread:.2} ms (source {source_spread:.2})"
                );
                assert!(
                    spread < source_spread + 4.0,
                    "{speed}x transient {i} spread {spread} ms vs source {source_spread}"
                );
            }
        }
    }

    #[test]
    fn live_speed_changes_do_not_click() {
        let input = stereo(vowel(120.0, 2.0));
        let mut stretch = TimeStretch::new(RATE, 0.5);
        let mut out = Vec::new();
        let chunk = 960 * 2;
        let mut offset = 0;
        let mut speed = 0.5;
        while offset < input.len() {
            let end = (offset + chunk).min(input.len());
            out.extend(stretch.process(input[offset..end].to_vec()));
            offset = end;
            if offset > input.len() / 4 && speed == 0.5 {
                stretch.set_speed(1.5);
                speed = 1.5;
            } else if offset > input.len() / 2 && speed == 1.5 {
                stretch.set_speed(0.75);
                speed = 0.75;
            }
        }
        out.extend(stretch.flush());
        let mono = left(&out);
        let source = left(&input);
        let mut source_step = 0.0f32;
        for pair in source.windows(2) {
            source_step = source_step.max((pair[1] - pair[0]).abs());
        }
        let mut worst = 0.0f32;
        for pair in mono.windows(2) {
            worst = worst.max((pair[1] - pair[0]).abs());
        }
        let margin = (0.06 * RATE as f32) as usize;
        let middle = &mono[margin..mono.len().saturating_sub(margin)];
        let rms = rms_series(middle, (0.040 * RATE as f32) as usize);
        let min = rms.iter().copied().fold(f32::MAX, f32::min);
        let max = rms.iter().copied().fold(0.0f32, f32::max);
        println!(
            "live speed: worst step {worst:.4} (source {source_step:.4}), rms ratio {:.3}",
            max / min.max(1e-6)
        );
        assert!(worst < source_step * 1.5, "speed-change click step {worst}");
        assert!(max / min.max(1e-6) < 1.35, "speed-change rms {min}..{max}");
    }

    fn worst_step(mono: &[f32]) -> f32 {
        mono.windows(2).fold(0.0f32, |m, pair| m.max((pair[1] - pair[0]).abs()))
    }

    fn quietest_block(mono: &[f32]) -> f32 {
        rms_series(mono, (0.010 * RATE as f32) as usize).into_iter().fold(f32::MAX, f32::min)
    }

    #[test]
    fn leaving_normal_speed_live_has_no_click_or_gap() {
        let input = sine(440.0, 1.0);
        for speed in [0.5, 0.75, 1.5, 2.0] {
            let mut stretch = TimeStretch::new(RATE, 1.0);
            let half = input.len() / 2;
            let mut out = stretch.process(input[..half].to_vec());
            stretch.set_speed(speed);
            for chunk in input[half..].chunks(960 * 2) {
                out.extend(stretch.process(chunk.to_vec()));
            }
            let mono = left(&out);
            let joint = half / 2;
            let around = &mono[joint - 960..joint + 4_800];
            let (step, quiet) = (worst_step(around), quietest_block(around));
            assert!(step < 0.035, "{speed}x: step {step} at the change");
            assert!(quiet > 0.2, "{speed}x: level drops to {quiet} at the change");
        }
    }

    #[test]
    fn returning_to_normal_speed_is_bit_exact_again() {
        let input = sine(440.0, 2.0);
        for speed in [0.5, 1.5, 2.0] {
            let mut stretch = TimeStretch::new(RATE, speed);
            let mut chunks = input.chunks(960 * 2);
            let mut out = Vec::new();
            for chunk in chunks.by_ref().take(25) {
                out.extend(stretch.process(chunk.to_vec()));
            }
            stretch.set_speed(1.0);
            for chunk in chunks.by_ref().take(40) {
                out.extend(stretch.process(chunk.to_vec()));
            }
            assert!(stretch.is_bypass(), "{speed}x: still processing at 1x");
            for chunk in chunks {
                let passed = stretch.process(chunk.to_vec());
                assert_eq!(passed, chunk, "{speed}x: 1x is not bit-exact");
                out.extend(passed);
            }
            assert!(stretch.flush().is_empty());
            let mono = left(&out);
            let step = worst_step(&mono);
            assert!(step < 0.035, "{speed}x: step {step}");
            assert!(quietest_block(&mono) > 0.2, "{speed}x: gap on the way back to 1x");
        }
    }

    #[test]
    fn transients_after_a_speed_change_leave_no_gaps() {
        let times: Vec<f32> = (1..19).map(|i| i as f32 * 0.21).collect();
        let input = stereo(click_train(4.0, &times, 0.2));
        for (first, second) in [(1.5, 1.25), (0.75, 0.5), (2.0, 0.5), (0.5, 2.0), (0.5, 0.5)] {
            let mut stretch = TimeStretch::new(RATE, first);
            let mut out = Vec::new();
            for (index, chunk) in input.chunks(960 * 2).enumerate() {
                if index == 100 {
                    stretch.set_speed(second);
                }
                out.extend(stretch.process(chunk.to_vec()));
            }
            let mono = left(&out);
            let quiet = quietest_block(&mono[4_800..mono.len() - 4_800]);
            // The phase reset at an attack dips the background briefly; it
            // must never fall silent.
            assert!(quiet > 0.025, "{first}x to {second}x: level drops to {quiet}");
        }
    }

    #[test]
    fn spoken_tracks_change_speed_cleanly_and_return_bit_exact() {
        let input = sine(220.0, 2.0);
        for speed in [0.5, 1.5, 2.0] {
            let mut stretch = TimeStretch::new(RATE, 1.0);
            stretch.set_speech(true);
            let mut chunks = input.chunks(960 * 2);
            let mut out = Vec::new();
            for chunk in chunks.by_ref().take(10) {
                out.extend(stretch.process(chunk.to_vec()));
            }
            stretch.set_speed(speed);
            for chunk in chunks.by_ref().take(40) {
                out.extend(stretch.process(chunk.to_vec()));
            }
            stretch.set_speed(1.0);
            for chunk in chunks.by_ref().take(10) {
                out.extend(stretch.process(chunk.to_vec()));
            }
            assert!(stretch.is_bypass(), "{speed}x: still processing at 1x");
            for chunk in chunks {
                assert_eq!(stretch.process(chunk.to_vec()), chunk, "{speed}x");
                out.extend_from_slice(chunk);
            }
            assert!(stretch.flush().is_empty());
            let mono = left(&out);
            assert!(worst_step(&mono) < 0.035, "{speed}x: step {}", worst_step(&mono));
            assert!(quietest_block(&mono) > 0.2, "{speed}x: gap {}", quietest_block(&mono));
        }
    }

    #[test]
    fn streaming_memory_is_bounded() {
        let mut stretch = TimeStretch::new(RATE, 0.5);
        let mut worst_input = 0usize;
        let mut worst_carry = 0usize;
        let mut chunk = vec![0.0f32; 960 * 2];
        for block in 0..200 {
            for (i, sample) in chunk.iter_mut().enumerate() {
                let frame = block * 960 + i / 2;
                *sample = 0.3 * (std::f32::consts::TAU * 220.0 * frame as f32 / RATE as f32).sin();
            }
            let out = stretch.process(chunk.clone());
            assert!(out.len() <= chunk.len() * 2 + stretch.window * 2);
            worst_input = worst_input.max(stretch.input.len());
            worst_carry = worst_carry.max(stretch.out_carry.len() / 2);
        }
        let _ = stretch.flush();
        // Rough CPU cost: time a longer stretch run (debug build here; release
        // is several times faster).
        let mut bench = TimeStretch::new(RATE, 0.5);
        let frames = (2.0 * RATE as f32) as usize;
        let bench_input: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let v = 0.3 * (std::f32::consts::TAU * 220.0 * t).sin()
                    + 0.1 * (std::f32::consts::TAU * 440.0 * t).sin();
                [v, v]
            })
            .collect();
        let started = std::time::Instant::now();
        let mut produced = 0usize;
        for chunk in bench_input.chunks(960 * 2) {
            produced += bench.process(chunk.to_vec()).len() / 2;
        }
        produced += bench.flush().len() / 2;
        let elapsed = started.elapsed();
        println!(
            "bounded memory: max input {} frames, max carry {} frames; {} frames of 0.5x output in {:?} ({:.0}x realtime, debug build)",
            worst_input,
            worst_carry,
            produced,
            elapsed,
            produced as f32 / RATE as f32 / elapsed.as_secs_f32()
        );
        assert!(
            worst_input < (0.25 * RATE as f32) as usize,
            "input buffer grew to {worst_input} frames"
        );
        assert!(worst_carry <= stretch.window + 4 * stretch.hop, "carry {worst_carry}");
    }
}
