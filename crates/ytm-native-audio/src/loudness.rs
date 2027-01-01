//! EBU R128 / ITU-R BS.1770 loudness measurement and boost-only normalization.
//!
//! The meter implements the two-stage K-weighting filter (a high shelf and an
//! RLB high-pass) designed for the stream's sample rate, 400 ms blocks with 75 %
//! overlap (100 ms hop), the -70 LUFS absolute gate and the -10 LU relative
//! gate. Stereo channels carry the BS.1770 weight 1.0 each; the sum of their
//! mean-square values gives the block loudness `-0.691 + 10 log10(z)`.
//!
//! Normalization is deliberately **boost-only** (owner decision): a track that
//! measures quieter than the target is raised towards it, while a track already
//! at or above the target plays at unity gain. There is no compressor, limiter
//! or soft clip anywhere: a boost is one constant gain per track, capped so the
//! true peak stays at or below -1 dBTP ([`PEAK_CEILING`]) and by
//! [`MAX_BOOST_DB`]. A track already hotter than that gets no boost and is never
//! attenuated. Because the cap needs the peak of the whole track, a track is
//! boosted only once it has been measured completely (see [`TrackNormalizer`]).

use std::collections::VecDeque;
use std::sync::OnceLock;

/// Default target integrated loudness (LUFS).
pub const DEFAULT_TARGET_LUFS: f32 = -14.0;
/// Lowest adjustable target (LUFS).
pub const MIN_TARGET_LUFS: f32 = -14.0;
/// Highest adjustable target (LUFS).
pub const MAX_TARGET_LUFS: f32 = -8.0;
/// Hard upper bound on any boost (dB).
pub const MAX_BOOST_DB: f32 = 24.0;
/// Highest true peak a boost may reach: -1 dBTP.
pub const PEAK_CEILING: f32 = 0.891_250_9;
/// Absolute gate (LUFS): blocks quieter than this are ignored.
pub const ABSOLUTE_GATE_LUFS: f32 = -70.0;
/// Relative gate (LU below the ungated mean): blocks lower than this are ignored.
pub const RELATIVE_GATE_LU: f32 = 10.0;
/// The BS.1770 loudness offset (`-0.691`).
pub const LOUDNESS_OFFSET: f64 = -0.691;

/// Inter-sample (true) peak oversampling factor minus one: 7 extra phases
/// between samples give 8x oversampling, which reads a full-band sine peak
/// within 0.05 dB even at fs/4 (4x alone can under-read by about 0.2 dB).
const TRUE_PEAK_PHASES: usize = 7;
/// Half-length of the true-peak interpolation filter (16 taps in total).
const TRUE_PEAK_HALF: usize = 8;
const TRUE_PEAK_TAPS: usize = TRUE_PEAK_HALF * 2;
/// Kaiser window shape for the interpolation filter.
const TRUE_PEAK_BETA: f64 = 8.0;

/// Clamp a target loudness, replacing non-finite values with the default.
pub fn clamp_target(target_lufs: f32) -> f32 {
    if target_lufs.is_finite() {
        target_lufs.clamp(MIN_TARGET_LUFS, MAX_TARGET_LUFS)
    } else {
        DEFAULT_TARGET_LUFS
    }
}

/// User setting for loudness normalization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessSetting {
    /// Normalization on (the default).
    pub enabled: bool,
    /// Integrated loudness target in LUFS (clamped to -14..=-8).
    pub target_lufs: f32,
}

impl Default for LoudnessSetting {
    fn default() -> Self {
        Self { enabled: true, target_lufs: DEFAULT_TARGET_LUFS }
    }
}

impl LoudnessSetting {
    /// Builds a setting with the target clamped to the supported range.
    pub fn new(enabled: bool, target_lufs: f32) -> Self {
        Self { enabled, target_lufs: clamp_target(target_lufs) }
    }

    /// Builds a setting from the stored values.
    pub fn from_setting(enabled: bool, target_lufs: f64) -> Self {
        Self::new(enabled, target_lufs as f32)
    }
}

/// A completed (or partial) measurement of one track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackLoudness {
    /// Integrated loudness in LUFS, `None` when the track is silent or gated out.
    pub measured_lufs: Option<f32>,
    /// Largest absolute raw sample value seen.
    pub peak: f32,
    /// Estimated inter-sample true peak (8x oversampled), at least `peak`.
    pub true_peak: f32,
}

impl Default for TrackLoudness {
    fn default() -> Self {
        Self { measured_lufs: None, peak: 0.0, true_peak: 0.0 }
    }
}

/// What the player reports about the current track's normalization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessStatus {
    /// Normalization is enabled in settings.
    pub enabled: bool,
    /// Target integrated loudness in LUFS.
    pub target_lufs: f32,
    /// Integrated loudness of the source (before any gain of ours): of the
    /// whole track when `complete`, otherwise preliminary.
    pub measured_lufs: Option<f32>,
    /// Boost currently applied in dB (0.0 means unchanged).
    pub gain_db: f32,
    /// The current stream is live, so the measurement is rolling.
    pub live: bool,
    /// The whole track has been measured.
    pub complete: bool,
    /// Playback jumped past a part, which the measurement therefore misses.
    pub partial: bool,
    /// The track's peaks allow less boost than the target asks for.
    pub capped: bool,
    /// The whole track was not known when it started, so it plays unchanged;
    /// what is measured now applies the next time.
    pub next_play: bool,
}

impl Default for LoudnessStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            target_lufs: DEFAULT_TARGET_LUFS,
            measured_lufs: None,
            gain_db: 0.0,
            live: false,
            complete: false,
            partial: false,
            capped: false,
            next_play: false,
        }
    }
}

/// One biquad section in transposed direct form II, with `f64` state.
#[derive(Debug, Clone, Copy, Default)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    s1: f64,
    s2: f64,
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 3]) -> Self {
        let a0 = a[0];
        Self {
            b0: b[0] / a0,
            b1: b[1] / a0,
            b2: b[2] / a0,
            a1: a[1] / a0,
            a2: a[2] / a0,
            s1: 0.0,
            s2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// The BS.1770 K-weighting filter: high shelf then RLB high-pass.
#[derive(Debug, Clone, Copy)]
struct KWeighting {
    shelf: Biquad,
    highpass: Biquad,
}

impl KWeighting {
    /// Designs the two filters for `rate` Hz following the ITU-R BS.1770 /
    /// libebur128 analog prototype and bilinear transform.
    fn new(rate: u32) -> Self {
        let fs = f64::from(rate.max(1));

        // Stage 1: high shelf (f0, gain and Q from BS.1770 / libebur128).
        let f0 = 1_681.974_450_955_533;
        let gain_db = 3.999_843_853_973_347;
        let q = 0.707_175_236_955_419_6;
        let k = (std::f64::consts::PI * f0 / fs).tan();
        let vh = 10f64.powf(gain_db / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;
        let shelf = Biquad::new(
            [
                (vh + vb * k / q + k * k) / a0,
                2.0 * (k * k - vh) / a0,
                (vh - vb * k / q + k * k) / a0,
            ],
            [1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
        );

        // Stage 2: RLB high-pass. The numerator stays [1, -2, 1] as in BS.1770.
        let f0 = 38.135_470_876_024_44;
        let q = 0.500_327_037_323_877_3;
        let k = (std::f64::consts::PI * f0 / fs).tan();
        let a0 = 1.0 + k / q + k * k;
        let highpass = Biquad::new(
            [1.0, -2.0, 1.0],
            [1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
        );

        Self { shelf, highpass }
    }

    fn process(&mut self, x: f64) -> f64 {
        self.highpass.process(self.shelf.process(x))
    }
}

fn loudness_of_power(power: f64) -> f64 {
    LOUDNESS_OFFSET + 10.0 * power.max(1e-30).log10()
}

fn power_of_loudness(loudness: f64) -> f64 {
    10f64.powf((loudness - LOUDNESS_OFFSET) / 10.0)
}

/// Polyphase taps for the 8x true-peak interpolator.
struct TruePeakTaps {
    phases: [[f32; TRUE_PEAK_TAPS]; TRUE_PEAK_PHASES],
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let mut k = 1.0;
    while term > sum * 1e-12 {
        term *= (x / (2.0 * k)).powi(2);
        sum += term;
        k += 1.0;
    }
    sum
}

fn build_true_peak_taps() -> TruePeakTaps {
    let mut phases = [[0.0f32; TRUE_PEAK_TAPS]; TRUE_PEAK_PHASES];
    let window = bessel_i0(TRUE_PEAK_BETA);
    let half = TRUE_PEAK_HALF as f64;
    for (phase, row) in phases.iter_mut().enumerate() {
        let offset = (phase + 1) as f64 / (TRUE_PEAK_PHASES + 1) as f64;
        let mut taps = [0.0f64; TRUE_PEAK_TAPS];
        let mut sum = 0.0;
        for (tap, value) in taps.iter_mut().enumerate() {
            let m = tap as f64 - (half - 1.0);
            let x = m - offset;
            let angle = std::f64::consts::PI * x;
            let sinc = if x == 0.0 { 1.0 } else { angle.sin() / angle };
            let edge = (x / half).clamp(-1.0, 1.0);
            let weight = if edge * edge >= 1.0 {
                0.0
            } else {
                bessel_i0(TRUE_PEAK_BETA * (1.0 - edge * edge).sqrt()) / window
            };
            *value = sinc * weight;
            sum += *value;
        }
        for (out, value) in row.iter_mut().zip(taps) {
            *out = (value / sum) as f32;
        }
    }
    TruePeakTaps { phases }
}

fn true_peak_taps() -> &'static TruePeakTaps {
    static TAPS: OnceLock<TruePeakTaps> = OnceLock::new();
    TAPS.get_or_init(build_true_peak_taps)
}

/// Streaming inter-sample peak estimator: keeps the last 16 samples and
/// evaluates seven interpolated points between the sample 8 positions back and
/// its successor, so every sample interval is oversampled 8x.
#[derive(Debug, Clone)]
struct TruePeakMeter {
    left: [f32; TRUE_PEAK_TAPS],
    right: [f32; TRUE_PEAK_TAPS],
    count: u64,
    peak: f32,
}

impl TruePeakMeter {
    fn new() -> Self {
        Self { left: [0.0; TRUE_PEAK_TAPS], right: [0.0; TRUE_PEAK_TAPS], count: 0, peak: 0.0 }
    }

    fn push(&mut self, left: f32, right: f32) {
        let left = if left.is_finite() { left } else { 0.0 };
        let right = if right.is_finite() { right } else { 0.0 };
        self.peak = self.peak.max(left.abs()).max(right.abs());
        let index = (self.count % TRUE_PEAK_TAPS as u64) as usize;
        self.left[index] = left;
        self.right[index] = right;
        let taps = true_peak_taps();
        let count = self.count as i64;
        let first = count - (TRUE_PEAK_TAPS as i64 - 1);
        for row in &taps.phases {
            let (mut sum_left, mut sum_right) = (0.0f32, 0.0f32);
            for (tap, &coefficient) in row.iter().enumerate() {
                let absolute = first + tap as i64;
                if absolute < 0 {
                    continue;
                }
                let index = (absolute as u64 % TRUE_PEAK_TAPS as u64) as usize;
                sum_left += self.left[index] * coefficient;
                sum_right += self.right[index] * coefficient;
            }
            self.peak = self.peak.max(sum_left.abs()).max(sum_right.abs());
        }
        self.count += 1;
    }

    /// Flushes the interpolation window with silence so the last samples are
    /// checked too.
    fn finish(&mut self) {
        for _ in 0..TRUE_PEAK_HALF {
            self.push(0.0, 0.0);
        }
    }

    fn peak(&self) -> f32 {
        self.peak
    }
}

/// Streaming BS.1770 integrated loudness meter for stereo interleaved `f32`.
#[derive(Debug, Clone)]
pub struct LoudnessMeter {
    rate: u32,
    /// Frames in one 100 ms hop.
    hop: usize,
    filters: [KWeighting; 2],
    hop_frames: usize,
    hop_energy: f64,
    recent_hops: VecDeque<f64>,
    block_powers: Vec<f64>,
    total_frames: u64,
    total_energy: f64,
    peak: f32,
    true_peak: TruePeakMeter,
    finished: bool,
}

impl LoudnessMeter {
    /// Creates a meter for stereo PCM at `rate` Hz.
    pub fn new(rate: u32) -> Self {
        let rate = rate.max(1);
        let hop = ((f64::from(rate) * 0.1).round() as usize).max(1);
        Self {
            rate,
            hop,
            filters: [KWeighting::new(rate), KWeighting::new(rate)],
            hop_frames: 0,
            hop_energy: 0.0,
            recent_hops: VecDeque::with_capacity(4),
            block_powers: Vec::new(),
            total_frames: 0,
            total_energy: 0.0,
            peak: 0.0,
            true_peak: TruePeakMeter::new(),
            finished: false,
        }
    }

    /// The sample rate this meter was designed for.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Feeds interleaved stereo samples. A trailing odd sample is ignored.
    pub fn process(&mut self, samples: &[f32]) {
        if self.finished {
            return;
        }
        for pair in samples.chunks_exact(2) {
            let (left, right) = (pair[0], pair[1]);
            let peak = left.abs().max(right.abs());
            if peak.is_finite() && peak > self.peak {
                self.peak = peak;
            }
            self.true_peak.push(left, right);
            let yl = self.filters[0].process(f64::from(left));
            let yr = self.filters[1].process(f64::from(right));
            // Both stereo channels carry the BS.1770 weight 1.0.
            let energy = yl * yl + yr * yr;
            self.hop_energy += energy;
            self.total_energy += energy;
            self.total_frames += 1;
            self.hop_frames += 1;
            if self.hop_frames == self.hop {
                self.hop_frames = 0;
                let hop_energy = std::mem::take(&mut self.hop_energy);
                if self.recent_hops.len() == 4 {
                    self.recent_hops.pop_front();
                }
                self.recent_hops.push_back(hop_energy);
                if self.recent_hops.len() == 4 {
                    let sum: f64 = self.recent_hops.iter().sum();
                    self.block_powers.push(sum / (self.hop * 4) as f64);
                }
            }
        }
    }

    /// Finishes a finite stream. A track shorter than one 400 ms block is
    /// measured as a single partial block rather than being rejected.
    pub fn finish(&mut self) -> Option<f32> {
        if !self.finished {
            self.finished = true;
            self.true_peak.finish();
            if self.block_powers.is_empty() && self.total_frames > 0 {
                self.block_powers.push(self.total_energy / self.total_frames as f64);
            }
        }
        self.integrated_loudness()
    }

    /// Whether [`Self::finish`] has been called.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Number of complete 400 ms blocks measured so far.
    pub fn block_count(&self) -> usize {
        self.block_powers.len()
    }

    /// Largest absolute raw sample value seen.
    pub fn peak(&self) -> f32 {
        self.peak
    }

    /// Estimated inter-sample true peak (8x oversampled), at least [`Self::peak`].
    pub fn true_peak(&self) -> f32 {
        self.true_peak.peak()
    }

    /// Integrated loudness in LUFS, with the absolute and relative gates.
    /// Returns `None` until a block exists or when every block is gated out.
    pub fn integrated_loudness(&self) -> Option<f32> {
        integrated_from_powers(&self.block_powers)
    }
}

fn integrated_from_powers(blocks: &[f64]) -> Option<f32> {
    if blocks.is_empty() {
        return None;
    }
    let absolute = power_of_loudness(f64::from(ABSOLUTE_GATE_LUFS));
    let (mut sum, mut count) = (0.0, 0usize);
    for &power in blocks {
        if power > absolute {
            sum += power;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    let ungated = sum / count as f64;
    let relative = power_of_loudness(loudness_of_power(ungated) - f64::from(RELATIVE_GATE_LU));
    let (mut sum, mut count) = (0.0, 0usize);
    for &power in blocks {
        if power > absolute && power > relative {
            sum += power;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some(loudness_of_power(sum / count as f64) as f32)
}

/// Measures a finite interleaved stereo buffer at `rate` Hz.
pub fn measure_samples(samples: &[f32], rate: u32) -> Option<f32> {
    let mut meter = LoudnessMeter::new(rate);
    meter.process(samples);
    meter.finish()
}

/// The boost in dB for a measured loudness and peak, using boost-only rules.
///
/// A track at or above `target_lufs` gets 0 dB. A quieter track is boosted by
/// the difference, limited to [`MAX_BOOST_DB`] and to the peak headroom that
/// keeps the boosted peak at or below [`PEAK_CEILING`].
pub fn boost_gain_db(measured_lufs: Option<f32>, target_lufs: f32, peak: f32) -> f32 {
    boost_gain_db_with_true_peak(measured_lufs, target_lufs, peak, peak)
}

/// Like [`boost_gain_db`], but caps the boost by the inter-sample true peak so
/// that an oversampled reconstruction cannot clip between samples.
pub fn boost_gain_db_with_true_peak(
    measured_lufs: Option<f32>,
    target_lufs: f32,
    peak: f32,
    true_peak: f32,
) -> f32 {
    let Some(measured) = measured_lufs.filter(|value| value.is_finite()) else {
        return 0.0;
    };
    let target = clamp_target(target_lufs);
    let wanted = (target - measured).max(0.0);
    if wanted <= 0.0 || !wanted.is_finite() {
        return 0.0;
    }
    let mut db = wanted.min(MAX_BOOST_DB);
    let raw = if peak.is_finite() { peak.max(0.0) } else { 0.0 };
    let inter = if true_peak.is_finite() { true_peak.max(0.0) } else { 0.0 };
    let limiting = raw.max(inter);
    if limiting > 0.0 {
        let headroom = 20.0 * (PEAK_CEILING / limiting).log10();
        if headroom <= 0.0 {
            return 0.0;
        }
        db = db.min(headroom);
    }
    db.clamp(0.0, MAX_BOOST_DB)
}

/// Converts dB to a linear factor.
pub fn linear_from_db(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Per-deck normalization state: the measurement of the track and the one
/// constant gain it plays with.
///
/// The meter only ever takes the track from its first frame without holes: what
/// a seek or a new stream repeats is skipped, and after a jump past the measured
/// part nothing more is taken until playback comes back to it. A measurement is
/// complete only when the end was reached that way.
///
/// The gain is decided from what is known when the track is first set up and
/// then stays. A measurement finishing later is used the next time the track
/// plays. Only a change of the setting works it out again.
#[derive(Debug, Clone)]
pub struct TrackNormalizer {
    rate: u32,
    meter: LoudnessMeter,
    /// A completed measurement of an earlier play.
    cached: Option<TrackLoudness>,
    /// Frame of the track the next decoded samples belong to.
    cursor: u64,
    /// Frames from the start that the meter has taken.
    covered: u64,
    setting: Option<LoudnessSetting>,
    /// The complete measurement the gain was worked out from.
    basis: Option<TrackLoudness>,
    ramp_current: f32,
    ramp_target: f32,
    ramp_from: f32,
    ramp_frames: u32,
    ramp_done: u32,
    gain_db: f32,
}

impl TrackNormalizer {
    /// Creates an empty normalizer for `rate` Hz audio.
    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1),
            meter: LoudnessMeter::new(rate.max(1)),
            cached: None,
            cursor: 0,
            covered: 0,
            setting: None,
            basis: None,
            ramp_current: 1.0,
            ramp_target: 1.0,
            ramp_from: 1.0,
            ramp_frames: 0,
            ramp_done: 0,
            gain_db: 0.0,
        }
    }

    /// Creates a normalizer seeded with a completed measurement (from cache).
    pub fn with_cached(rate: u32, cached: Option<TrackLoudness>) -> Self {
        Self { cached, ..Self::new(rate) }
    }

    /// Changes the sample rate. The meter's filters belong to one rate, so an
    /// unfinished measurement starts over; the decoder is expected to deliver
    /// from the start again, or [`Self::seek_to`] says where it goes on.
    pub fn reset_rate(&mut self, rate: u32) {
        let rate = rate.max(1);
        if rate == self.rate {
            return;
        }
        self.rate = rate;
        self.meter = LoudnessMeter::new(rate);
        self.cursor = 0;
        self.covered = 0;
    }

    /// The samples fed from now on start at `frame` of the track.
    pub fn seek_to(&mut self, frame: u64) {
        self.cursor = frame;
    }

    /// Whether playback has jumped past what has been measured.
    pub fn has_gap(&self) -> bool {
        !self.is_complete() && self.cursor > self.covered
    }

    /// Feeds decoded raw stereo samples, before any gain of ours.
    pub fn feed(&mut self, samples: &[f32]) {
        let frames = (samples.len() / 2) as u64;
        let start = self.cursor;
        self.cursor += frames;
        if self.cached.is_some() || self.meter.is_finished() || start > self.covered {
            return;
        }
        let seen = (self.covered - start).min(frames) as usize;
        self.meter.process(&samples[seen * 2..]);
        self.covered = self.covered.max(self.cursor);
    }

    /// Marks the end of the stream; completes the measurement if it has no hole.
    pub fn finish(&mut self) {
        if self.cached.is_none() && !self.has_gap() {
            self.meter.finish();
        }
    }

    /// Whether the whole track has been measured.
    pub fn is_complete(&self) -> bool {
        self.cached.is_some() || self.meter.is_finished()
    }

    /// The integrated loudness of the source: of the whole track when
    /// complete, otherwise of the part measured so far.
    pub fn measured_lufs(&self) -> Option<f32> {
        match self.cached {
            Some(cached) => cached.measured_lufs,
            None => self.meter.integrated_loudness(),
        }
    }

    /// The completed measurement, when the whole track has been seen.
    pub fn measurement(&self) -> Option<TrackLoudness> {
        if self.cached.is_some() {
            return self.cached;
        }
        self.meter.is_finished().then(|| TrackLoudness {
            measured_lufs: self.meter.integrated_loudness(),
            peak: self.meter.peak(),
            true_peak: self.meter.true_peak(),
        })
    }

    /// The gain selected for the setting, in dB.
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Takes in the setting. The gain is worked out on the first call and when
    /// the setting changes, never because more of the track was measured.
    pub fn update(&mut self, setting: LoudnessSetting, rate: u32) {
        if self.setting == Some(setting) {
            return;
        }
        let basis = self.measurement().or(self.basis);
        self.hold(setting, basis, rate);
    }

    /// The complete measurement the gain now comes from, if there was one.
    pub fn basis(&self) -> Option<TrackLoudness> {
        self.basis
    }

    /// Sets the gain from `basis` whatever has been measured since: a play
    /// taken up again (a retry) goes on at the level it started with.
    pub fn hold(&mut self, setting: LoudnessSetting, basis: Option<TrackLoudness>, rate: u32) {
        self.setting = Some(setting);
        self.basis = basis;
        self.gain_db = match self.basis {
            Some(basis) if setting.enabled => boost_gain_db_with_true_peak(
                basis.measured_lufs,
                setting.target_lufs,
                basis.peak,
                basis.true_peak,
            ),
            _ => 0.0,
        };
        let target = linear_from_db(self.gain_db);
        if target != self.ramp_target {
            self.ramp_from = self.ramp_current;
            self.ramp_target = target;
            self.ramp_frames = (f64::from(rate.max(1)) * 0.05).max(1.0) as u32;
            self.ramp_done = 0;
        }
    }

    /// Jumps the ramp straight to its target (used before a track's first
    /// sample so a known boost starts at full level instead of fading in).
    pub fn snap_gain(&mut self) {
        self.ramp_current = self.ramp_target;
        self.ramp_done = self.ramp_frames;
    }

    /// The track's gain, without advancing the ramp.
    pub fn effective_gain(&self) -> f32 {
        self.ramp_target
    }

    /// Advances the ramp after a setting change by one frame.
    pub fn next_gain(&mut self) -> f32 {
        if self.ramp_done < self.ramp_frames {
            self.ramp_done += 1;
            let t = self.ramp_done as f32 / self.ramp_frames.max(1) as f32;
            // Raised-cosine ramp: zero slope at both ends, so a gain change
            // never adds a step (or a slope corner) to the waveform.
            let curve = 0.5 - 0.5 * (std::f32::consts::PI * t.clamp(0.0, 1.0)).cos();
            self.ramp_current = self.ramp_from + (self.ramp_target - self.ramp_from) * curve;
        } else {
            self.ramp_current = self.ramp_target;
        }
        self.ramp_current
    }

    /// Applies the gain to one stereo frame, cleaning non-finite values.
    pub fn apply(&mut self, left: f32, right: f32) -> (f32, f32) {
        let gain = self.next_gain();
        let clean = |value: f32| {
            let scaled = value * gain;
            if scaled.is_finite() { scaled } else { 0.0 }
        };
        (clean(left), clean(right))
    }

    /// Snapshot for the UI and tests.
    pub fn status(&self, setting: LoudnessSetting, live: bool) -> LoudnessStatus {
        let measured = self.measured_lufs();
        let wanted = self
            .basis
            .and_then(|basis| basis.measured_lufs)
            .map_or(0.0, |lufs| (setting.target_lufs - lufs).clamp(0.0, MAX_BOOST_DB));
        LoudnessStatus {
            enabled: setting.enabled,
            target_lufs: setting.target_lufs,
            measured_lufs: measured,
            gain_db: if setting.enabled { self.gain_db } else { 0.0 },
            live,
            complete: self.is_complete(),
            partial: self.has_gap(),
            capped: setting.enabled && wanted - self.gain_db > 0.05,
            next_play: setting.enabled && !live && self.basis.is_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn sine(hz: f32, peak: f32, seconds: f32) -> Vec<f32> {
        let frames = (seconds * RATE as f32) as usize;
        (0..frames)
            .flat_map(|i| {
                let sample = peak * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin();
                [sample, sample]
            })
            .collect()
    }

    fn silence(seconds: f32) -> Vec<f32> {
        vec![0.0; (seconds * RATE as f32) as usize * 2]
    }

    #[test]
    fn k_weighting_matches_bs1770_at_48k() {
        let k = KWeighting::new(RATE);
        assert!((k.shelf.b0 - 1.535_124_859_586_97).abs() < 1e-12);
        assert!((k.shelf.b1 - -2.691_696_189_406_38).abs() < 1e-12);
        assert!((k.shelf.b2 - 1.198_392_810_852_85).abs() < 1e-12);
        assert!((k.shelf.a1 - -1.690_659_293_182_41).abs() < 1e-12);
        assert!((k.shelf.a2 - 0.732_480_774_215_85).abs() < 1e-12);
        assert!((k.highpass.b0 - 1.0).abs() < 1e-12);
        assert!((k.highpass.b1 - -2.0).abs() < 1e-12);
        assert!((k.highpass.b2 - 1.0).abs() < 1e-12);
        assert!((k.highpass.a1 - -1.990_047_454_833_98).abs() < 1e-12);
        assert!((k.highpass.a2 - 0.990_072_250_366_21).abs() < 1e-12);
    }

    #[test]
    fn reference_sine_measures_expected_loudness() {
        // 997 Hz is the BS.1770 reference frequency. With exact K-weighting, a
        // stereo sine of peak amplitude -23 dBFS (RMS -26 dBFS per channel)
        // measures -23 LUFS; a -20 dBFS peak stereo sine measures about -20 LUFS
        // because two channels add 3 dB. (A single channel at -20 dBFS peak is
        // about -23 LUFS.)
        let reference = 10f32.powf(-23.0 / 20.0);
        let measured = measure_samples(&sine(997.0, reference, 3.0), RATE).unwrap();
        assert!((measured - -23.0).abs() < 0.15, "{measured}");

        let peak_minus_20 = 10f32.powf(-20.0 / 20.0);
        let stereo = measure_samples(&sine(997.0, peak_minus_20, 3.0), RATE).unwrap();
        assert!((stereo - -20.0).abs() < 0.15, "{stereo}");

        let mono_like: Vec<f32> = sine(997.0, peak_minus_20, 3.0)
            .chunks_exact(2)
            .flat_map(|frame| [frame[0], 0.0])
            .collect();
        let left_only = measure_samples(&mono_like, RATE).unwrap();
        assert!((left_only - -23.0).abs() < 0.15, "{left_only}");
    }

    #[test]
    fn measurement_works_at_44_1khz() {
        let frames = (3.0 * 44_100.0) as usize;
        let peak = 10f32.powf(-23.0 / 20.0);
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let sample = peak * (std::f32::consts::TAU * 997.0 * i as f32 / 44_100.0).sin();
                [sample, sample]
            })
            .collect();
        let measured = measure_samples(&samples, 44_100).unwrap();
        assert!((measured - -23.0).abs() < 0.2, "{measured}");
    }

    #[test]
    fn relative_gate_ignores_quiet_sections() {
        // 2 s at roughly -8 LUFS then 2 s at roughly -30 LUFS: the quiet half is
        // more than 10 LU below the ungated mean and is gated out.
        let mut samples = sine(997.0, 0.5, 2.0);
        samples.extend(sine(997.0, 0.03, 2.0));
        let measured = measure_samples(&samples, RATE).unwrap();
        let loud_only = measure_samples(&sine(997.0, 0.5, 2.0), RATE).unwrap();
        assert!((measured - loud_only).abs() < 0.5, "{measured} vs {loud_only}");

        // Two equally loud halves are both kept (the relative gate is 10 LU).
        let mut equal = sine(997.0, 0.2, 2.0);
        equal.extend(sine(997.0, 0.2, 2.0));
        let measured = measure_samples(&equal, RATE).unwrap();
        let single = measure_samples(&sine(997.0, 0.2, 2.0), RATE).unwrap();
        assert!((measured - single).abs() < 0.1, "{measured} vs {single}");
    }

    #[test]
    fn absolute_gate_and_short_tracks() {
        // Silence and a very quiet signal below -70 LUFS are gated out.
        assert!(measure_samples(&silence(1.0), RATE).is_none());
        let tiny = measure_samples(&sine(997.0, 1e-5, 1.0), RATE);
        assert!(tiny.is_none_or(|l| l < -70.0));

        // A track shorter than one 400 ms block is measured as one partial block.
        let short = measure_samples(&sine(997.0, 0.1, 0.2), RATE).unwrap();
        let long = measure_samples(&sine(997.0, 0.1, 2.0), RATE).unwrap();
        assert!((short - long).abs() < 0.5, "{short} vs {long}");

        // Shorter than a 100 ms hop still produces a finite measurement.
        let tiny_track = measure_samples(&sine(997.0, 0.1, 0.02), RATE).unwrap();
        assert!(tiny_track.is_finite());
    }

    #[test]
    fn boost_only_rules_and_headroom_cap() {
        // A track at or above target is unchanged (never attenuated).
        assert_eq!(boost_gain_db(Some(-9.2), -14.0, 0.9), 0.0);
        assert_eq!(boost_gain_db(Some(-14.0), -14.0, 0.5), 0.0);
        // A quiet track is boosted to the target.
        let gain = boost_gain_db(Some(-20.0), -14.0, 0.05);
        assert!((gain - 6.0).abs() < 1e-4, "{gain}");
        // Peak headroom caps the boost (0.5 -> -1 dBTP is about +5.0 dB).
        let capped = boost_gain_db(Some(-30.0), -14.0, 0.5);
        let expected = 20.0 * (PEAK_CEILING / 0.5).log10();
        assert!((capped - expected).abs() < 1e-3, "{capped} vs {expected}");
        // Never more than the hard maximum.
        let max = boost_gain_db(Some(-60.0), -14.0, 0.0001);
        assert!(max <= MAX_BOOST_DB + 1e-4, "{max}");
        // Already above full scale: no boost, and no attenuation either.
        assert_eq!(boost_gain_db(Some(-30.0), -14.0, 1.2), 0.0);
        // Silence has no measurement and stays unity.
        assert_eq!(boost_gain_db(None, -14.0, 0.0), 0.0);
        // Disabled setting produces unity gain.
        let mut normalizer = TrackNormalizer::with_cached(
            RATE,
            Some(TrackLoudness { measured_lufs: Some(-25.0), peak: 0.05, true_peak: 0.05 }),
        );
        normalizer.update(LoudnessSetting::new(false, -14.0), RATE);
        assert_eq!(normalizer.gain_db(), 0.0);
        assert_eq!(normalizer.effective_gain(), 1.0);
        normalizer.update(LoudnessSetting::new(true, -14.0), RATE);
        assert!((normalizer.gain_db() - 11.0).abs() < 1e-3);
    }

    #[test]
    fn target_is_clamped_and_settings_parse() {
        assert_eq!(clamp_target(f32::NAN), DEFAULT_TARGET_LUFS);
        assert_eq!(clamp_target(-99.0), MIN_TARGET_LUFS);
        assert_eq!(clamp_target(0.0), MAX_TARGET_LUFS);
        assert_eq!(LoudnessSetting::from_setting(true, -14.0).target_lufs, -14.0);
        assert!(LoudnessSetting::default().enabled);
        assert_eq!(LoudnessSetting::default().target_lufs, -14.0);
    }

    #[test]
    fn a_play_taken_up_again_keeps_its_level() {
        let setting = LoudnessSetting::default();
        let measured = TrackLoudness { measured_lufs: Some(-26.0), peak: 0.05, true_peak: 0.05 };
        // It started unmeasured; the measurement arrived during the play.
        let mut again = TrackNormalizer::with_cached(RATE, Some(measured));
        again.hold(setting, None, RATE);
        again.update(setting, RATE);
        assert_eq!(again.next_gain(), 1.0);
        // The user changing the setting may move it.
        again.update(LoudnessSetting::new(true, -11.0), RATE);
        assert!(again.gain_db() > 10.0);
    }

    fn cached(lufs: f32, peak: f32, true_peak: f32) -> TrackNormalizer {
        let measurement = TrackLoudness { measured_lufs: Some(lufs), peak, true_peak };
        TrackNormalizer::with_cached(RATE, Some(measurement))
    }

    #[test]
    fn the_gain_is_capped_at_minus_1_dbtp_and_says_so() {
        let mut normalizer = cached(-30.0, 0.5, 0.707);
        let setting = LoudnessSetting::new(true, -8.0);
        normalizer.update(setting, RATE);
        assert!((normalizer.effective_gain() * 0.707 - PEAK_CEILING).abs() < 1e-4);
        assert!(normalizer.status(setting, false).capped);
        for hot in [PEAK_CEILING, 1.0, 1.2] {
            let mut normalizer = cached(-30.0, hot, hot);
            normalizer.update(setting, RATE);
            assert_eq!(normalizer.effective_gain(), 1.0);
            assert!(normalizer.status(setting, false).capped);
        }
        let mut reached = cached(-20.0, 0.05, 0.05);
        reached.update(setting, RATE);
        assert!(!reached.status(setting, false).capped);
        assert!((reached.gain_db() - 12.0).abs() < 1e-3);
    }

    #[test]
    fn the_gain_never_moves_while_a_track_is_still_being_measured() {
        let setting = LoudnessSetting::default();
        let mut normalizer = TrackNormalizer::new(RATE);
        normalizer.update(setting, RATE);
        for _ in 0..30 {
            normalizer.feed(&sine(997.0, 0.05, 0.1));
            normalizer.update(setting, RATE);
            assert_eq!(normalizer.next_gain(), 1.0);
        }
        let status = normalizer.status(setting, false);
        assert!(!status.complete && status.next_play && status.measured_lufs.is_some());
        normalizer.finish();
        normalizer.update(setting, RATE);
        assert_eq!(normalizer.next_gain(), 1.0, "the result applies the next time");
        // The next play has it from the first sample, and it stays.
        let mut next = TrackNormalizer::with_cached(RATE, normalizer.measurement());
        next.update(setting, RATE);
        next.snap_gain();
        let gain = next.next_gain();
        assert!(gain > 2.0);
        next.feed(&sine(997.0, 0.9, 1.0));
        next.update(setting, RATE);
        assert_eq!(next.next_gain(), gain);
    }

    /// The owner's report on 0.8.2: -23 LUFS running and a loud sound, 13 s
    /// later -16 LUFS and a drop of 7 dB, at a target of -10.
    #[test]
    fn a_rising_running_value_does_not_move_the_song_that_is_playing() {
        let setting = LoudnessSetting::new(true, -10.0);
        let mut audio = sine(997.0, 0.0708, 30.0);
        audio.extend(sine(997.0, 0.1585, 150.0));
        let mut first = TrackNormalizer::new(RATE);
        first.update(setting, RATE);
        let mut seen = Vec::new();
        for chunk in audio.chunks(RATE as usize * 2) {
            first.feed(chunk);
            first.update(setting, RATE);
            assert_eq!(first.next_gain(), 1.0);
            let status = first.status(setting, false);
            assert!(!status.complete && status.gain_db == 0.0);
            seen.extend(status.measured_lufs);
        }
        assert!((seen[20] - -23.0).abs() < 0.1 && (seen[seen.len() - 1] - -16.4).abs() < 0.5);
        first.finish();
        let mut repeat = TrackNormalizer::with_cached(RATE, first.measurement());
        repeat.update(setting, RATE);
        repeat.snap_gain();
        let gain = repeat.next_gain();
        assert!((20.0 * gain.log10() - (-10.0 - seen[seen.len() - 1])).abs() < 0.1);
        for chunk in audio.chunks(RATE as usize * 2) {
            repeat.feed(chunk);
            repeat.update(setting, RATE);
            assert_eq!(repeat.next_gain(), gain);
        }
    }

    /// Feeds `audio[from..to]` (seconds), as a decoder would after a seek.
    fn play_part(normalizer: &mut TrackNormalizer, audio: &[f32], from: f32, to: f32) {
        let at = |s: f32| (s * RATE as f32) as usize;
        normalizer.seek_to(at(from) as u64);
        for chunk in audio[at(from) * 2..at(to) * 2].chunks(1_920) {
            normalizer.feed(chunk);
        }
    }

    #[test]
    fn seeks_neither_count_audio_twice_nor_leave_holes() {
        let mut audio = sine(997.0, 0.2, 5.0);
        audio.extend(sine(997.0, 0.05, 5.0));
        let whole = measure_samples(&audio, RATE).unwrap();

        // Back and over the same part again.
        let mut normalizer = TrackNormalizer::new(RATE);
        play_part(&mut normalizer, &audio, 0.0, 4.0);
        play_part(&mut normalizer, &audio, 1.0, 10.0);
        normalizer.finish();
        assert_eq!(normalizer.measurement().unwrap().measured_lufs, Some(whole));

        // Forward past what was measured: no result, until it is filled in.
        let mut normalizer = TrackNormalizer::new(RATE);
        play_part(&mut normalizer, &audio, 0.0, 2.0);
        play_part(&mut normalizer, &audio, 7.0, 10.0);
        normalizer.finish();
        assert!(normalizer.has_gap() && normalizer.measurement().is_none());
        play_part(&mut normalizer, &audio, 1.0, 10.0);
        normalizer.finish();
        assert_eq!(normalizer.measurement().unwrap().measured_lufs, Some(whole));

        // Starting in the middle (resume) measures nothing.
        let mut normalizer = TrackNormalizer::new(RATE);
        play_part(&mut normalizer, &audio, 5.0, 10.0);
        normalizer.finish();
        assert!(normalizer.measurement().is_none() && normalizer.measured_lufs().is_none());
    }

    /// A 1 kHz stereo sine in parts of `(dBFS peak, seconds)`, as EBU Tech 3341
    /// describes its test signals.
    fn ebu(rate: u32, parts: &[(f64, f64)], channels: [f32; 2]) -> Vec<f32> {
        let mut out = Vec::new();
        let mut frame = 0u64;
        for &(db, seconds) in parts {
            let amplitude = 10f64.powf(db / 20.0);
            for _ in 0..(seconds * f64::from(rate)) as u64 {
                let phase = std::f64::consts::TAU * 1_000.0 * frame as f64 / f64::from(rate);
                let sample = (amplitude * phase.sin()) as f32;
                out.extend([sample * channels[0], sample * channels[1]]);
                frame += 1;
            }
        }
        out
    }

    #[test]
    fn ebu_tech_3341_integrated_loudness_within_a_tenth() {
        type Case = (&'static str, &'static [(f64, f64)], f32);
        let cases: [Case; 5] = [
            ("1: -23 dBFS", &[(-23.0, 20.0)], -23.0),
            ("2: -33 dBFS", &[(-33.0, 20.0)], -33.0),
            ("3: relative gate", &[(-36.0, 10.0), (-23.0, 60.0), (-36.0, 10.0)], -23.0),
            (
                "4: absolute gate",
                &[(-72.0, 10.0), (-36.0, 10.0), (-23.0, 60.0), (-36.0, 10.0), (-72.0, 10.0)],
                -23.0,
            ),
            ("5: two levels", &[(-26.0, 20.0), (-20.0, 20.1), (-26.0, 20.0)], -23.0),
        ];
        for rate in [44_100, 48_000] {
            for (name, parts, want) in cases {
                let got = measure_samples(&ebu(rate, parts, [1.0, 1.0]), rate).unwrap();
                println!("{rate} Hz case {name}: want {want}, got {got:.3}");
                assert!((got - want).abs() <= 0.1, "{rate} {name}: {got}");
                // One channel alone carries half the power: 3.01 LU less.
                let got = measure_samples(&ebu(rate, parts, [1.0, 0.0]), rate).unwrap();
                println!("{rate} Hz case {name}, left only: got {got:.3}");
                assert!((got - (want - 3.01)).abs() <= 0.1, "{rate} {name} mono: {got}");
            }
        }
    }

    #[test]
    fn true_peak_reads_between_samples() {
        // A sine at fs/4 with a 45 degree phase has samples at only ±0.7071,
        // while the waveform between them reaches 1.0.
        let frames = 24_000;
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let value = (std::f32::consts::TAU * 12_000.0 * i as f32 / RATE as f32
                    + std::f32::consts::FRAC_PI_4)
                    .sin();
                [value, value]
            })
            .collect();
        let mut meter = LoudnessMeter::new(RATE);
        meter.process(&samples);
        assert!((meter.peak() - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01, "{}", meter.peak());
        let _ = meter.finish();
        let true_peak = meter.true_peak();
        assert!((true_peak - 1.0).abs() < 0.04, "true peak {true_peak}");

        // For a lower frequency whose sample grid is close to the crest, the
        // true peak stays just above the raw sample peak.
        let tone: Vec<f32> = (0..RATE as usize)
            .flat_map(|i| {
                let v = 0.25 * (std::f32::consts::TAU * 997.0 * i as f32 / RATE as f32).sin();
                [v, v]
            })
            .collect();
        let mut meter = LoudnessMeter::new(RATE);
        meter.process(&tone);
        let _ = meter.finish();
        assert!(meter.true_peak() >= meter.peak());
        assert!(meter.true_peak() < 0.26, "{}", meter.true_peak());
    }

    #[test]
    fn true_peak_headroom_caps_boost() {
        let sample_cap = boost_gain_db(Some(-30.0), -14.0, 0.5);
        let capped = boost_gain_db_with_true_peak(Some(-30.0), -14.0, 0.5, 0.707);
        let expected = 20.0 * (PEAK_CEILING / 0.707f32).log10();
        assert!((capped - expected).abs() < 1e-3, "{capped} vs {expected}");
        assert!(capped < sample_cap);
        let mut normalizer = TrackNormalizer::with_cached(
            RATE,
            Some(TrackLoudness { measured_lufs: Some(-30.0), peak: 0.5, true_peak: 0.707 }),
        );
        normalizer.update(LoudnessSetting::new(true, -10.0), RATE);
        assert!(normalizer.effective_gain() * 0.707 <= PEAK_CEILING + 1e-4);
    }

    #[test]
    fn boosted_output_stays_below_the_true_peak_ceiling() {
        // fs/4 at 45 degrees: raw samples peak at 0.3536 while the waveform
        // reaches 0.5 between them. A sample-peak cap would boost this by
        // PEAK_CEILING/0.3536 and reach 1.26; the true-peak cap stops at -1 dBTP.
        let samples: Vec<f32> = (0..RATE as usize)
            .flat_map(|i| {
                let value = 0.5
                    * (std::f32::consts::TAU * 12_000.0 * i as f32 / RATE as f32
                        + std::f32::consts::FRAC_PI_4)
                        .sin();
                [value, value]
            })
            .collect();
        let mut meter = LoudnessMeter::new(RATE);
        meter.process(&samples);
        let _ = meter.finish();
        // The abrupt start also has a little band-limited edge overshoot; use
        // the measured value so the test checks the cap, not an estimate.
        let measured = TrackLoudness {
            measured_lufs: Some(-30.0),
            peak: meter.peak(),
            true_peak: meter.true_peak(),
        };
        assert!(measured.peak < 0.36, "{}", measured.peak);
        assert!((measured.true_peak - 0.5).abs() < 0.02, "{}", measured.true_peak);
        let mut normalizer = TrackNormalizer::with_cached(RATE, Some(measured));
        normalizer.update(LoudnessSetting::new(true, -10.0), RATE);
        normalizer.snap_gain();
        let mut out = Vec::with_capacity(samples.len());
        for pair in samples.chunks_exact(2) {
            let (left, right) = normalizer.apply(pair[0], pair[1]);
            out.extend([left, right]);
        }
        let mut meter = LoudnessMeter::new(RATE);
        meter.process(&out);
        let _ = meter.finish();
        let true_peak = meter.true_peak();
        assert!(true_peak <= PEAK_CEILING + 0.01, "boosted true peak {true_peak}");
        assert!(true_peak > PEAK_CEILING - 0.05, "{true_peak}");
    }

    #[test]
    fn gain_ramp_is_smooth_at_both_ends() {
        let mut normalizer = TrackNormalizer::with_cached(
            RATE,
            Some(TrackLoudness { measured_lufs: Some(-26.0), peak: 0.05, true_peak: 0.05 }),
        );
        normalizer.update(LoudnessSetting::default(), RATE);
        let target = normalizer.effective_gain();
        assert!(target > 2.0);
        let first = normalizer.next_gain();
        assert!((first - 1.0).abs() < (target - 1.0) * 0.001, "{first}");
        let mut previous = first;
        let mut steps = Vec::new();
        for _ in 0..(RATE / 20) {
            let gain = normalizer.next_gain();
            steps.push((gain - previous).abs());
            previous = gain;
        }
        assert!((previous - target).abs() < 1e-3, "{previous} vs {target}");
        // Raised cosine: the first step is a tiny fraction of the largest.
        let largest = steps.iter().copied().fold(0.0f32, f32::max);
        assert!(steps[0] < largest * 0.05, "first step {} vs {largest}", steps[0]);
        assert!(steps[steps.len() - 1] < largest * 0.05, "last step {}", steps[steps.len() - 1]);
    }
}
