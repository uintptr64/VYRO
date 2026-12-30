//! Band-limited sample-rate conversion for stereo `f32`.
//!
//! A polyphase windowed sinc (Kaiser), used once per stream and only when the
//! output device runs at a different rate than the audio. The filter delay is
//! compensated, so output frame 0 lines up with input frame 0.

/// Zero crossings kept on each side when upsampling.
const HALF_TAPS: usize = 96;
/// Filter phases; positions between two phases are interpolated.
const PHASES: usize = 256;
/// Kaiser window shape (about 90 dB stop-band).
const BETA: f64 = 9.0;

/// One stereo frame.
pub type Frame = (f32, f32);

/// Streaming converter from `in_rate` to `out_rate`.
pub struct Resampler {
    in_rate: u32,
    out_rate: u32,
    half: usize,
    /// `PHASES + 1` rows of `2 * half` coefficients.
    table: Vec<f32>,
    buffer: Vec<Frame>,
    /// Integer input position of the next output, as an index into `buffer`.
    position: usize,
    /// Fraction of an input frame, in units of `1 / out_rate`.
    fraction: u64,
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

impl Resampler {
    /// A converter between two rates. Rates are clamped to 8..384 kHz so a
    /// hostile container header cannot expand a packet without bound.
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_rate = in_rate.clamp(8_000, 384_000);
        let out_rate = out_rate.clamp(8_000, 384_000);
        // Downsampling needs a lower cut-off and proportionally more taps.
        let ratio = (f64::from(out_rate) / f64::from(in_rate)).min(1.0);
        let half = if in_rate == out_rate {
            0
        } else {
            ((HALF_TAPS as f64 / ratio).ceil() as usize).min(1024)
        };
        let mut table = Vec::new();
        if half > 0 {
            // Cycles per input sample, centred just under the lower Nyquist so
            // that the transition band ends there.
            let cutoff = 0.5 * ratio * 0.966;
            let window = bessel_i0(BETA);
            table.reserve((PHASES + 1) * 2 * half);
            for phase in 0..=PHASES {
                let start = table.len();
                let offset = phase as f64 / PHASES as f64;
                let mut sum = 0.0;
                for tap in 0..2 * half {
                    let x = tap as f64 - (half as f64 - 1.0) - offset;
                    let angle = 2.0 * std::f64::consts::PI * cutoff * x;
                    let sinc = if x == 0.0 { 1.0 } else { angle.sin() / angle };
                    let edge = (x / half as f64).clamp(-1.0, 1.0);
                    let value = sinc * bessel_i0(BETA * (1.0 - edge * edge).sqrt()) / window;
                    sum += value;
                    table.push(value as f32);
                }
                let scale = (1.0 / sum) as f32;
                for value in &mut table[start..] {
                    *value *= scale;
                }
            }
        }
        let history = half.saturating_sub(1);
        Self {
            in_rate,
            out_rate,
            half,
            table,
            buffer: vec![(0.0, 0.0); history],
            position: history,
            fraction: 0,
        }
    }

    /// Input rate in Hz.
    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    /// Converts a block; some frames are held back until more input arrives.
    pub fn process(&mut self, frames: Vec<Frame>) -> Vec<Frame> {
        if self.half == 0 {
            return frames;
        }
        self.buffer.extend(frames);
        self.run()
    }

    /// The frames still held back, at the end of the stream.
    pub fn flush(&mut self) -> Vec<Frame> {
        if self.half == 0 {
            return Vec::new();
        }
        self.buffer.extend(std::iter::repeat_n((0.0, 0.0), self.half));
        let out = self.run();
        self.buffer.clear();
        self.buffer.resize(self.half - 1, (0.0, 0.0));
        self.position = self.half - 1;
        self.fraction = 0;
        out
    }

    fn run(&mut self) -> Vec<Frame> {
        let width = 2 * self.half;
        let out_rate = u64::from(self.out_rate);
        let mut out = Vec::new();
        while self.position + self.half < self.buffer.len() {
            let phase = self.fraction as f64 * PHASES as f64 / out_rate as f64;
            let row = (phase as usize).min(PHASES - 1);
            let blend = (phase - row as f64) as f32;
            let low = &self.table[row * width..(row + 1) * width];
            let high = &self.table[(row + 1) * width..(row + 2) * width];
            let input = &self.buffer[self.position + 1 - self.half..self.position + 1 + self.half];
            let (mut left, mut right) = (0.0f32, 0.0f32);
            for ((frame, &a), &b) in input.iter().zip(low).zip(high) {
                let coefficient = a + (b - a) * blend;
                left += frame.0 * coefficient;
                right += frame.1 * coefficient;
            }
            out.push((left, right));
            self.fraction += u64::from(self.in_rate);
            self.position += (self.fraction / out_rate) as usize;
            self.fraction %= out_rate;
        }
        let used = (self.position + 1 - self.half).min(self.buffer.len());
        self.buffer.drain(..used);
        self.position -= used;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f64, frames: usize) -> Vec<Frame> {
        (0..frames)
            .map(|i| {
                let v = (2.0 * std::f64::consts::PI * hz * i as f64 / f64::from(rate)).sin() * 0.5;
                (v as f32, v as f32)
            })
            .collect()
    }

    fn convert(in_rate: u32, out_rate: u32, input: &[Frame]) -> Vec<Frame> {
        let mut resampler = Resampler::new(in_rate, out_rate);
        let mut out = Vec::new();
        // The chunk size of an AAC packet.
        for chunk in input.chunks(1024) {
            out.extend(resampler.process(chunk.to_vec()));
        }
        out.extend(resampler.flush());
        out
    }

    /// Signal to everything else, against the ideal tone at the output rate.
    fn snr_db(out: &[Frame], rate: u32, hz: f64) -> f64 {
        let ideal = tone(rate, hz, out.len());
        let edge = 1_000;
        let (mut signal, mut noise) = (0.0f64, 0.0f64);
        for (got, want) in out[edge..out.len() - edge].iter().zip(&ideal[edge..]) {
            signal += f64::from(want.0).powi(2);
            noise += f64::from(got.0 - want.0).powi(2);
        }
        10.0 * (signal / noise.max(1e-30)).log10()
    }

    #[test]
    fn sine_sweep_is_clean_across_the_audio_band() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (48_000, 96_000)] {
            for hz in [50.0, 440.0, 1_000.0, 5_000.0, 10_000.0, 15_000.0, 18_000.0, 19_500.0] {
                let out = convert(from, to, &tone(from, hz, from as usize / 2));
                let snr = snr_db(&out, to, hz);
                println!("{from}->{to} {hz} Hz: {snr:.1} dB");
                assert!(snr > 75.0, "{from}->{to} {hz} Hz: {snr:.1} dB");
                let want = (from as usize / 2) as f64 * f64::from(to) / f64::from(from);
                assert!((out.len() as f64 - want).abs() <= 2.0, "length {} {want}", out.len());
            }
        }
    }

    fn amplitude(out: &[Frame], rate: u32, hz: f64) -> f64 {
        let edge = (rate as usize / 4).min(out.len() / 4);
        let middle = &out[edge..out.len().saturating_sub(edge)];
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, frame) in middle.iter().enumerate() {
            let angle = 2.0 * std::f64::consts::PI * hz * i as f64 / f64::from(rate);
            re += f64::from(frame.0) * angle.cos();
            im += f64::from(frame.0) * angle.sin();
        }
        2.0 * (re * re + im * im).sqrt() / middle.len().max(1) as f64
    }

    #[test]
    fn low_frequencies_keep_their_level_across_rate_pairs() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (22_050, 48_000),
            (32_000, 48_000),
            (24_000, 48_000),
            (16_000, 48_000),
            (48_000, 96_000),
            (44_100, 96_000),
        ] {
            for hz in [20.0, 30.0, 40.0, 60.0, 100.0, 120.0] {
                let input = tone(from, hz, from as usize / 2);
                let out = convert(from, to, &input);
                let got = amplitude(&out, to, hz);
                assert!((got - 0.5).abs() < 0.01, "{from}->{to} {hz} Hz: amplitude {got:.4}");
            }
        }
    }

    #[test]
    fn low_frequencies_survive_short_packet_blocks() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100)] {
            for hz in [20.0, 60.0, 120.0] {
                let input = tone(from, hz, from as usize / 2);
                let mut resampler = Resampler::new(from, to);
                let mut out = Vec::new();
                for chunk in input.chunks(120) {
                    out.extend(resampler.process(chunk.to_vec()));
                }
                out.extend(resampler.flush());
                let got = amplitude(&out, to, hz);
                assert!(
                    (got - 0.5).abs() < 0.01,
                    "{from}->{to} {hz} Hz short blocks: amplitude {got:.4}"
                );
            }
        }
    }

    #[test]
    fn downsampling_removes_what_would_alias() {
        let out = convert(96_000, 44_100, &tone(96_000, 30_000.0, 48_000));
        let peak = out[1_000..out.len() - 1_000].iter().fold(0.0f32, |p, f| p.max(f.0.abs()));
        assert!(peak < 0.001, "alias peak {peak}");
    }

    #[test]
    fn equal_rates_pass_through_and_hostile_rates_stay_bounded() {
        let input = tone(48_000, 1_000.0, 512);
        let mut resampler = Resampler::new(48_000, 48_000);
        assert_eq!(resampler.process(input.clone()), input);
        assert!(resampler.flush().is_empty());
        for rate in [0, 1, u32::MAX] {
            let out = convert(rate, 48_000, &[(0.5, 0.5); 100]);
            assert!(out.len() <= 1_000, "hostile rate expanded to {}", out.len());
        }
    }
}
