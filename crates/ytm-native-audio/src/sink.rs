//! Audio output: paced null sink and WASAPI on Windows via cpal.
//!
//! Every sink takes stereo `f32` PCM at its own [`AudioSink::rate`]; the decoder
//! produces exactly that, so nothing is resampled twice. On build-host (no working sound) the null sink paces in real time so
//! position, pause and the 10-minute measurement behave like a real device.
//! No sink writes decoded audio to disk.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::config::OutputConfig;
use crate::error::NativeAudioError;

/// The listening volume (0..=1), shared with the output end so that a change is
/// heard at once instead of after the queued audio.
#[derive(Debug)]
pub struct Gain(AtomicU32);

impl Gain {
    /// Starts at `value`.
    pub fn new(value: f32) -> Self {
        Self(AtomicU32::new(value.to_bits()))
    }

    /// Changes the volume.
    pub fn set(&self, value: f32) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }

    /// The volume now wanted.
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// Seconds queued for the device at which the writer goes to sleep, and at
/// which it comes back.
const QUEUE_FULL: f64 = 1.9;
const QUEUE_LOW: f64 = 1.5;

/// Time over which a volume change (of any size) is spread.
const RAMP_SECONDS: f32 = 0.015;
/// Fade before a pause, seek, skip or stop: long enough that a low note does
/// not thump, short enough that the control still feels immediate.
const FADE_OUT_SECONDS: f32 = 0.04;
/// Fade when sound starts again.
const FADE_IN_SECONDS: f32 = 0.015;
/// Way down from the last sample when the queue runs dry.
const TAIL_SECONDS: f32 = 0.01;
/// Extra time after the fade has been played out before the device is stopped,
/// covering clock and latency reporting error on real devices.
const STOP_MARGIN: Duration = Duration::from_millis(20);
/// Longest a hold waits for the device callback; a device that stops calling
/// back is not waited for longer than this.
const HOLD_TIMEOUT: Duration = Duration::from_secs(1);

/// Raised cosine from 0 to 1: flat at both ends, so a ramp adds no corner.
fn raised_cosine(t: f32) -> f32 {
    0.5 - 0.5 * (std::f32::consts::PI * t.clamp(0.0, 1.0)).cos()
}

/// Sample layout of a PCM output device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DeviceFormat {
    /// 32-bit IEEE float (the usual Windows shared-mode mix format).
    #[default]
    F32,
    /// 64-bit IEEE float.
    F64,
    /// 8-bit signed integer.
    I8,
    /// 8-bit unsigned integer.
    U8,
    /// 16-bit signed integer.
    I16,
    /// 16-bit unsigned integer.
    U16,
    /// 24-bit signed integer in a 32-bit container.
    I24,
    /// 24-bit unsigned integer in a 32-bit container.
    U24,
    /// 32-bit signed integer.
    I32,
    /// 32-bit unsigned integer.
    U32,
    /// 64-bit signed integer.
    I64,
    /// 64-bit unsigned integer.
    U64,
}

impl DeviceFormat {
    /// Bits of precision of one sample.
    pub fn bits(self) -> u32 {
        match self {
            Self::F32 => 32,
            Self::F64 => 64,
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I24 | Self::U24 => 24,
            Self::I32 | Self::U32 => 32,
            Self::I64 | Self::U64 => 64,
        }
    }

    /// Whether samples are IEEE floating point instead of integer PCM.
    pub fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }

    /// Short name used in logs and diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::I8 => "i8",
            Self::U8 => "u8",
            Self::I16 => "i16",
            Self::U16 => "u16",
            Self::I24 => "i24",
            Self::U24 => "u24",
            Self::I32 => "i32",
            Self::U32 => "u32",
            Self::I64 => "i64",
            Self::U64 => "u64",
        }
    }

    fn is_unsigned(self) -> bool {
        matches!(self, Self::U8 | Self::U16 | Self::U24 | Self::U32 | Self::U64)
    }

    /// Simulates this device path: converts a sample and returns it back as
    /// `f32` in the device's nominal range, for tests that measure the output
    /// chain including integer quantization.
    pub fn encode_f32(self, sample: f32, dither: &mut TpdfDither) -> f32 {
        if self.is_float() {
            return full_scale(sample);
        }
        let bits = self.bits();
        let signed = if self.is_unsigned() {
            quantize_unsigned(sample, bits, dither) as i128 - (1i128 << (bits - 1))
        } else {
            quantize_signed(sample, bits, dither)
        };
        let scale = (1u64 << (bits - 1)) as f64;
        (signed as f64 / scale) as f32
    }
}

/// One stream/device format the endpoint accepts, with its rate range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatRange {
    /// Lowest supported sample rate.
    pub min_rate: u32,
    /// Highest supported sample rate.
    pub max_rate: u32,
    /// Channel count.
    pub channels: u16,
    /// Sample format.
    pub format: DeviceFormat,
}

/// The concrete format chosen for an output stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputFormat {
    /// Sample rate in Hz.
    pub rate: u32,
    /// Channel count.
    pub channels: u16,
    /// Sample format.
    pub format: DeviceFormat,
}

/// How desirable a sample format is for music playback. Floating point is
/// first because it is the shared-mode engine's own precision and needs no
/// integer quantization; wider integer formats follow.
fn format_rank(format: DeviceFormat) -> u32 {
    match format {
        DeviceFormat::F32 => 100,
        DeviceFormat::I32 => 92,
        DeviceFormat::U32 => 91,
        DeviceFormat::I24 => 88,
        DeviceFormat::U24 => 87,
        DeviceFormat::F64 => 85,
        DeviceFormat::I64 => 84,
        DeviceFormat::U64 => 83,
        DeviceFormat::I16 => 70,
        DeviceFormat::U16 => 69,
        DeviceFormat::I8 => 40,
        DeviceFormat::U8 => 39,
    }
}

/// Picks the best stream format from what the endpoint reports. The device's
/// mix format keeps playback away from the OS resampler and keeps its speaker
/// layout; within that rate and channel count the highest-quality format wins.
/// If the endpoint cannot use the default rate/channel count, a stereo config
/// is tried before falling back to the mix format unchanged.
pub fn choose_output_format(default: OutputFormat, supported: &[FormatRange]) -> OutputFormat {
    if supported.is_empty() || default.channels == 0 {
        return default;
    }
    let best_for = |channels: u16| -> Option<OutputFormat> {
        supported
            .iter()
            .filter(|range| range.channels == channels && range.max_rate >= range.min_rate)
            .filter_map(|range| {
                if range.min_rate == 0 {
                    return None;
                }
                let rate = default.rate.clamp(range.min_rate, range.max_rate);
                Some((
                    rate.abs_diff(default.rate),
                    std::cmp::Reverse(format_rank(range.format)),
                    OutputFormat { rate, channels, format: range.format },
                ))
            })
            .min_by_key(|&(distance, rank, _)| (distance, rank))
            .map(|(_, _, format)| format)
    };
    best_for(default.channels)
        .or_else(|| (default.channels != 2).then(|| best_for(2)).flatten())
        .unwrap_or(default)
}

/// Triangular (TPDF) dither for integer device formats. One difference of two
/// uniform values covers two LSB peak to peak, so rounding distortion becomes
/// signal-independent noise instead of harmonics. Realtime-safe: no
/// allocation, locks or system calls.
pub struct TpdfDither {
    state: u64,
}

impl Default for TpdfDither {
    fn default() -> Self {
        Self::new()
    }
}

impl TpdfDither {
    /// A fresh deterministic generator.
    pub fn new() -> Self {
        Self { state: 0x9E37_79B9_7F4A_7C15 }
    }

    fn next_unit(&mut self) -> f64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let bits = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
        bits as f64 * (1.0 / 9_007_199_254_740_992.0)
    }

    fn tpdf(&mut self) -> f64 {
        self.next_unit() - self.next_unit()
    }
}

/// A float sample as the device gets it. This is the only clip in the chain
/// and it comes after the volume, so that a song's peaks above full scale
/// survive a turned-down volume and the system mixer's limiter never has to
/// work. Samples within full scale are untouched.
fn full_scale(sample: f32) -> f32 {
    if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 }
}

/// Rounds to the nearest signed integer value with TPDF dither and clips to
/// the range of a `bits`-wide signed PCM sample. Non-finite input is silence.
fn quantize_signed(sample: f32, bits: u32, dither: &mut TpdfDither) -> i128 {
    if !sample.is_finite() || bits == 0 || bits > 64 {
        return 0;
    }
    let scale = 1i128 << (bits - 1);
    let scaled = f64::from(sample) * (scale as f64) + dither.tpdf();
    (scaled.round() as i128).clamp(-scale, scale - 1)
}

/// Like [`quantize_signed`], offset to the unsigned range `0..=2^bits-1`.
fn quantize_unsigned(sample: f32, bits: u32, dither: &mut TpdfDither) -> u128 {
    if bits == 0 || bits > 64 {
        return 0;
    }
    let offset = 1i128 << (bits - 1);
    (quantize_signed(sample, bits, dither) + offset).max(0) as u128
}

/// Conversion into one device sample type, using the shared dither/rounding
/// rules above. Only the Windows output path encodes directly into device
/// primitives; other targets use [`DeviceFormat::encode_f32`] for tests.
#[cfg(windows)]
pub(crate) trait PcmSample: Copy {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self;
}

#[cfg(windows)]
impl PcmSample for f32 {
    fn encode(sample: f32, _: &mut TpdfDither) -> Self {
        full_scale(sample)
    }
}

#[cfg(windows)]
impl PcmSample for f64 {
    fn encode(sample: f32, _: &mut TpdfDither) -> Self {
        f64::from(full_scale(sample))
    }
}

#[cfg(windows)]
impl PcmSample for i8 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_signed(sample, 8, dither) as i8
    }
}

#[cfg(windows)]
impl PcmSample for u8 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_unsigned(sample, 8, dither) as u8
    }
}

#[cfg(windows)]
impl PcmSample for i16 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_signed(sample, 16, dither) as i16
    }
}

#[cfg(windows)]
impl PcmSample for u16 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_unsigned(sample, 16, dither) as u16
    }
}

#[cfg(windows)]
impl PcmSample for i32 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_signed(sample, 32, dither) as i32
    }
}

#[cfg(windows)]
impl PcmSample for u32 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_unsigned(sample, 32, dither) as u32
    }
}

#[cfg(windows)]
impl PcmSample for i64 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_signed(sample, 64, dither) as i64
    }
}

#[cfg(windows)]
impl PcmSample for u64 {
    fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
        quantize_unsigned(sample, 64, dither) as u64
    }
}

/// What the playback thread and the device callback tell each other.
struct Transport {
    /// Silence is wanted: the callback fades out and then takes nothing more.
    hold: AtomicBool,
    /// Silent frames handed to the device since it was asked to hold.
    silent: AtomicUsize,
    /// The largest buffer the device has asked for, in frames.
    buffer: AtomicUsize,
    underruns: AtomicU64,
    /// Nanoseconds after `origin` when the first silent frame written during
    /// this hold will have finished playing out of the device; 0 until then.
    silence_played: AtomicU64,
    /// Monotonic base for `silence_played`.
    origin: Instant,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            hold: AtomicBool::new(false),
            silent: AtomicUsize::new(0),
            buffer: AtomicUsize::new(0),
            underruns: AtomicU64::new(0),
            silence_played: AtomicU64::new(0),
            origin: Instant::now(),
        }
    }
}

/// What the device callback does: take queued samples, apply the volume
/// (sliding to a new value over [`RAMP_SECONDS`]) and ramp every start and
/// stop, so that the output never jumps.
struct OutputStage {
    ring: Arc<SpscF32Ring>,
    gain: Arc<Gain>,
    transport: Arc<Transport>,
    current: f32,
    /// The volume `step` leads to, and the frames a change takes.
    target: f32,
    step: f32,
    ramp_frames: f32,
    channels: usize,
    rate: u32,
    fed: bool,
    /// Where the fade stands: 0 silent, 1 full.
    level: f32,
    up: f32,
    down: f32,
    /// The frame last handed out, and the one a dry queue is left from.
    last: Vec<f32>,
    tail_from: Vec<f32>,
    tail_left: usize,
    tail_frames: usize,
}

impl OutputStage {
    fn new(
        ring: Arc<SpscF32Ring>,
        gain: Arc<Gain>,
        transport: Arc<Transport>,
        rate: u32,
        channels: u16,
    ) -> Self {
        let rate = rate.max(1) as f32;
        let channels = usize::from(channels).max(1);
        Self {
            current: gain.get(),
            target: gain.get(),
            step: 0.0,
            ramp_frames: (rate * RAMP_SECONDS).max(1.0),
            ring,
            gain,
            transport,
            channels,
            rate: rate.max(1.0) as u32,
            fed: false,
            level: 0.0,
            up: 1.0 / (rate * FADE_IN_SECONDS),
            down: 1.0 / (rate * FADE_OUT_SECONDS),
            last: vec![0.0; channels],
            tail_from: vec![0.0; channels],
            tail_left: 0,
            tail_frames: (rate * TAIL_SECONDS) as usize,
        }
    }

    /// Fills one device buffer of whole frames without allocating or locking.
    #[cfg(test)]
    fn fill<T>(&mut self, data: &mut [T], mut convert: impl FnMut(f32) -> T) {
        self.fill_at(data, &mut convert, Duration::ZERO);
    }

    /// Fills one device buffer of whole frames without allocating or locking.
    /// `play_delay` is how long after the callback starts the first frame of
    /// this buffer will be played by the device.
    fn fill_at<T>(
        &mut self,
        data: &mut [T],
        mut convert: impl FnMut(f32) -> T,
        play_delay: Duration,
    ) {
        let target = self.gain.get();
        if target != self.target {
            self.target = target;
            self.step = (target - self.current).abs() / self.ramp_frames;
        }
        let hold = self.transport.hold.load(Ordering::Acquire);
        let base_ns = self.transport.origin.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let delay_ns = play_delay.as_nanos().min(u64::MAX as u128) as u64;
        let mut silent = 0;
        let mut frames = 0usize;
        for frame in data.chunks_mut(self.channels) {
            let frame_index = frames;
            frames += 1;
            self.current += (target - self.current).clamp(-self.step, self.step);
            let wanted = !hold || self.level > 0.0;
            let have = wanted && self.ring.ready(self.channels);
            let mut weight = 0.0;
            if have {
                self.fed = true;
                self.level = if hold {
                    (self.level - self.down).max(0.0)
                } else {
                    (self.level + self.up).min(1.0)
                };
                weight = raised_cosine(self.level) * self.current;
                // Faded to the end: what follows is not an underrun.
                self.fed = !(hold && self.level == 0.0);
            } else if wanted && std::mem::take(&mut self.fed) {
                self.transport.underruns.fetch_add(u64::from(!hold), Ordering::Relaxed);
                self.tail_from.copy_from_slice(&self.last);
                self.tail_left = self.tail_frames;
                self.level = 0.0;
            } else if hold {
                self.level = 0.0;
            }
            let tail = if self.tail_left > 0 {
                self.tail_left -= 1;
                raised_cosine(self.tail_left as f32 / self.tail_frames as f32)
            } else {
                0.0
            };
            if hold && !have && self.tail_left == 0 {
                if silent == 0 && self.transport.silent.load(Ordering::Relaxed) == 0 {
                    // The end of this silent frame is when the fade (or the
                    // underrun tail) has completely left the device.
                    let frame_ns =
                        (frame_index as u64).saturating_mul(1_000_000_000) / u64::from(self.rate);
                    let one_frame_ns = 1_000_000_000 / u64::from(self.rate);
                    let deadline = base_ns
                        .saturating_add(delay_ns)
                        .saturating_add(frame_ns)
                        .saturating_add(one_frame_ns)
                        .max(1);
                    self.transport.silence_played.store(deadline, Ordering::Release);
                }
                silent += 1;
            }
            for (channel, slot) in frame.iter_mut().enumerate() {
                let mut value = if have { self.ring.pop().unwrap_or(0.0) * weight } else { 0.0 };
                value += self.tail_from.get(channel).copied().unwrap_or(0.0) * tail;
                if let Some(last) = self.last.get_mut(channel) {
                    *last = value;
                }
                *slot = convert(value);
            }
        }
        self.transport.buffer.fetch_max(frames, Ordering::Relaxed);
        if hold {
            self.transport.silent.fetch_add(silent, Ordering::Release);
        }
    }
}

/// Lays stereo frames out for a device with `device_channels` channels: mono
/// gets a phase-safe downmix, extra channels stay silent.
pub fn map_channels(samples: &[f32], device_channels: u16) -> Vec<f32> {
    let mut out = Vec::new();
    map_channels_into(samples, device_channels, &mut out);
    out
}

/// [`map_channels`] into a buffer that is reused from block to block.
fn map_channels_into(samples: &[f32], device_channels: u16, out: &mut Vec<f32>) {
    let channels = usize::from(device_channels);
    out.clear();
    out.reserve(samples.len() / 2 * channels);
    if channels == 1 {
        // A plain (L+R)/2 cancels out-of-phase bass completely. Choose the
        // mid (L+R) or side (L-R) signal for this block by energy, so a track
        // with inverted bass keeps its low end on a mono endpoint while an
        // ordinary in-phase stereo mix is still the usual average.
        let (mut mid_energy, mut side_energy) = (0.0f64, 0.0f64);
        for pair in samples.chunks_exact(2) {
            let mid = f64::from((pair[0] + pair[1]) * 0.5);
            let side = f64::from((pair[0] - pair[1]) * 0.5);
            mid_energy += mid * mid;
            side_energy += side * side;
        }
        let use_side = side_energy > mid_energy;
        for pair in samples.chunks_exact(2) {
            let value =
                if use_side { (pair[0] - pair[1]) * 0.5 } else { (pair[0] + pair[1]) * 0.5 };
            out.push(if value.is_finite() { value } else { 0.0 });
        }
        return;
    }
    for pair in samples.chunks_exact(2) {
        match channels {
            0 => {}
            _ => {
                out.extend_from_slice(pair);
                out.extend(std::iter::repeat_n(0.0, channels - 2));
            }
        }
    }
}

/// Single-producer/single-consumer float ring buffer safe for a real-time
/// audio callback: no locks, no allocation and no blocking on either side.
/// Atomics only; the producer is the playback thread, the consumer the audio
/// callback.
pub(crate) struct SpscF32Ring {
    slots: Vec<AtomicU32>,
    head: AtomicUsize,
    tail: AtomicUsize,
    /// The consumer skips everything before this index.
    flush_to: AtomicUsize,
    capacity: usize,
}

impl SpscF32Ring {
    pub(crate) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(2);
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(AtomicU32::new(0));
        }
        let (head, tail, flush_to) = Default::default();
        Self { slots, head, tail, flush_to, capacity }
    }

    fn available(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Relaxed);
        self.capacity.saturating_sub(tail.wrapping_sub(head))
    }

    /// Producer: pushes as many samples as fit and returns the count written.
    pub(crate) fn push_some(&self, samples: &[f32]) -> usize {
        let free = self.available();
        let count = samples.len().min(free);
        if count == 0 {
            return 0;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        for (offset, sample) in samples.iter().take(count).enumerate() {
            let index = tail.wrapping_add(offset) % self.capacity;
            self.slots[index].store(sample.to_bits(), Ordering::Relaxed);
        }
        self.tail.store(tail.wrapping_add(count), Ordering::Release);
        count
    }

    /// Samples waiting to be played. What a flush has dropped is not waiting,
    /// even before the consumer has stepped over it: a writer that counted it
    /// would sleep on an all but empty queue after a seek.
    pub(crate) fn queued(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let flush_to = self.flush_to.load(Ordering::Relaxed);
        let dropped = flush_to.wrapping_sub(head);
        let from = if dropped <= self.capacity { flush_to } else { head };
        self.tail.load(Ordering::Relaxed).wrapping_sub(from).min(self.capacity)
    }

    /// Consumer: whether `count` samples are there, after any flush.
    fn ready(&self, count: usize) -> bool {
        self.skip_flushed();
        let head = self.head.load(Ordering::Relaxed);
        self.tail.load(Ordering::Acquire).wrapping_sub(head) >= count
    }

    fn skip_flushed(&self) {
        let head = self.head.load(Ordering::Relaxed);
        let skip = self.flush_to.load(Ordering::Acquire).wrapping_sub(head);
        if skip != 0 && skip <= self.capacity {
            self.head.store(head.wrapping_add(skip), Ordering::Release);
        }
    }

    /// Consumer (real-time callback): returns one sample without allocating or
    /// locking, or `None` when the buffer is empty (caller fills silence).
    pub(crate) fn pop(&self) -> Option<f32> {
        self.skip_flushed();
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let value = self.slots[head % self.capacity].load(Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Some(f32::from_bits(value))
    }

    /// Producer: asks the consumer to drop what is buffered now (a seek). Safe
    /// while the consumer is reading.
    pub(crate) fn flush(&self) {
        self.flush_to.store(self.tail.load(Ordering::Relaxed), Ordering::Release);
    }

    /// Whether everything written has been consumed.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.head.load(Ordering::Acquire) == self.tail.load(Ordering::Acquire)
    }
}

/// Output sink contract.
pub trait AudioSink: Send {
    /// The sample rate [`Self::write`] expects.
    fn rate(&self) -> u32 {
        48_000
    }
    /// Channel count of the device output.
    fn channels(&self) -> u16 {
        2
    }
    /// Short name of the device sample format.
    fn sample_format(&self) -> &'static str {
        "f32"
    }
    /// Holds or releases buffered audio.
    fn set_paused(&mut self, _paused: bool) {}
    /// Drops buffered audio (after a seek).
    fn flush(&mut self) {}
    /// Whether pausing, flushing and finishing fade the sound by themselves.
    fn fades(&self) -> bool {
        false
    }
    /// How long the writer may sleep before the queue needs topping up; `None`
    /// while it has room. Anything that changes what is to be written must cut
    /// that sleep short.
    fn spare_time(&self) -> Option<Duration> {
        None
    }
    /// Waits until buffered audio has been played (the end of a track), until
    /// `cancel` says otherwise or the device stops taking audio.
    fn drain(&mut self, cancel: &dyn Fn() -> bool) {
        let mut shrunk = (f64::MAX, Instant::now());
        while !cancel() {
            let queued = self.queued_seconds().unwrap_or(0.0);
            if queued < shrunk.0 {
                shrunk = (queued, Instant::now());
            }
            if queued <= 0.01 || shrunk.1.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// Writes stereo f32 samples. Implementations may block to pace
    /// real time or to bound their queue.
    fn write(&mut self, samples: &[f32]) -> Result<(), NativeAudioError>;
    /// Flushes/finishes output and stops the sink.
    fn finish(&mut self) -> Result<(), NativeAudioError>;
    /// Seconds written but not yet played, when the sink knows.
    fn queued_seconds(&self) -> Option<f64> {
        None
    }
    /// Times the device ran out of audio while playing.
    fn underruns(&self) -> u64 {
        0
    }
}

/// Real-time pacing helper for the null sink.
struct Pacer {
    last_write: Option<Instant>,
}

impl Pacer {
    fn new() -> Self {
        Self { last_write: None }
    }

    fn pace(&mut self, frames: u64) {
        let now = Instant::now();
        let target = Duration::from_secs_f64(frames as f64 / 48_000.0);
        if let Some(last) = self.last_write {
            let elapsed = now.saturating_duration_since(last);
            if target > elapsed {
                std::thread::sleep(target - elapsed);
            }
        }
        self.last_write = Some(Instant::now());
    }
}

/// Discards audio in real time.
pub struct NullSink {
    pacer: Pacer,
    frames_written: u64,
    fail_after_writes: Option<u32>,
    writes_so_far: u32,
}

impl NullSink {
    /// Creates a paced null sink.
    pub fn new() -> Self {
        Self { pacer: Pacer::new(), frames_written: 0, fail_after_writes: None, writes_so_far: 0 }
    }

    /// Creates a sink that fails once after `writes` successful writes (tests).
    pub fn faulty(writes: u32) -> Self {
        Self {
            pacer: Pacer::new(),
            frames_written: 0,
            fail_after_writes: Some(writes),
            writes_so_far: 0,
        }
    }

    /// Frames written since creation.
    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }
}

impl AudioSink for NullSink {
    fn write(&mut self, samples: &[f32]) -> Result<(), NativeAudioError> {
        if let Some(limit) = self.fail_after_writes {
            if self.writes_so_far >= limit {
                return Err(NativeAudioError::Output {
                    detail: "simulated output device change".to_owned(),
                });
            }
            self.writes_so_far += 1;
        }
        let frames = (samples.len() / 2) as u64;
        self.frames_written += frames;
        self.pacer.pace(frames);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), NativeAudioError> {
        Ok(())
    }
}

/// What a test sink was given, shared with the test.
#[derive(Clone, Default)]
pub struct Capture(std::sync::Arc<std::sync::Mutex<CaptureState>>);

#[derive(Default)]
struct CaptureState {
    samples: Vec<f32>,
    opened: u32,
    /// `(sink number, frames)` of every write that succeeded.
    log: Vec<(u32, usize)>,
    writes: u32,
    fail_at: Vec<u32>,
    refuse_opens: u32,
    rate_after_failure: u32,
    failed: bool,
    /// Times a [`TestDevice`]'s queue ran dry while it played.
    underruns: u64,
    /// `(rate, buffer frames, pipeline latency frames, device format)` of a
    /// [`TestDevice`].
    device: Option<(u32, usize, usize, DeviceFormat)>,
}

impl Capture {
    fn lock(&self) -> std::sync::MutexGuard<'_, CaptureState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A capture that records what the speakers of a device with a buffer of
    /// `buffer` frames would get, through the real callback and its ramps.
    pub fn device(rate: u32, buffer: usize) -> Self {
        Self::device_with_latency(rate, buffer, 0)
    }

    /// Like [`Self::device`], with the device's integer or float sample
    /// format applied after the callback, including rounding, dither and
    /// clipping. The capture still stores the resulting values as `f32`.
    pub fn device_with_format(rate: u32, buffer: usize, format: DeviceFormat) -> Self {
        Self::device_with_latency_format(rate, buffer, 0, format)
    }

    /// Like [`Self::device`], with `latency` frames of device pipeline
    /// (WASAPI stream latency and endpoint buffer) beyond the client buffer.
    /// Stopping the device cuts whatever is still in that pipeline.
    pub fn device_with_latency(rate: u32, buffer: usize, latency: usize) -> Self {
        Self::device_with_latency_format(rate, buffer, latency, DeviceFormat::F32)
    }

    fn device_with_latency_format(
        rate: u32,
        buffer: usize,
        latency: usize,
        format: DeviceFormat,
    ) -> Self {
        let capture = Self::default();
        capture.lock().device = Some((rate, buffer.max(2), latency, format));
        capture
    }

    /// Stereo frames written so far.
    pub fn frames(&self) -> usize {
        self.lock().samples.len() / 2
    }

    /// Times a test device ran out of audio while playing.
    pub fn underruns(&self) -> u64 {
        self.lock().underruns
    }

    /// Forgets what was recorded so far (long runs).
    pub fn clear(&self) {
        self.lock().samples.clear();
    }

    /// Everything written so far, interleaved.
    pub fn samples(&self) -> Vec<f32> {
        self.lock().samples.clone()
    }

    /// Sinks opened so far.
    pub fn opened(&self) -> u32 {
        self.lock().opened
    }

    /// `(sink number from 1, frames)` of every write.
    pub fn log(&self) -> Vec<(u32, usize)> {
        self.lock().log.clone()
    }

    /// Plays a device change: the writes numbered in `at` (from 1) fail, the
    /// first failure is followed by `refuse_opens` failing opens, and sinks
    /// opened after it run at `rate` (0 keeps 48 kHz).
    pub fn fail(&self, at: &[u32], refuse_opens: u32, rate: u32) {
        let mut state = self.lock();
        state.fail_at = at.to_vec();
        state.refuse_opens = refuse_opens;
        state.rate_after_failure = rate;
    }

    fn open_device(&self, gain: Arc<Gain>) -> Option<Box<dyn AudioSink>> {
        let (rate, buffer, latency, format) = {
            let mut state = self.lock();
            let device = state.device?;
            state.opened += 1;
            device
        };
        let ring = device_ring(rate, 2);
        let transport = Arc::new(Transport::default());
        let stage = OutputStage::new(Arc::clone(&ring), gain, Arc::clone(&transport), rate, 2);
        let device = TestDevice::open(self.clone(), rate, buffer, latency, format, stage);
        Some(Box::new(DeviceSink {
            device,
            ring,
            transport,
            rate,
            channels: 2,
            format,
            paused: false,
            converted: Vec::new(),
        }))
    }

    fn open(&self) -> Result<CaptureSink, NativeAudioError> {
        let mut state = self.lock();
        if state.failed && state.refuse_opens > 0 {
            state.refuse_opens -= 1;
            return Err(NativeAudioError::Output { detail: "simulated: not ready".to_owned() });
        }
        state.opened += 1;
        let rate = match state.rate_after_failure {
            rate if state.failed && rate > 0 => rate,
            _ => 48_000,
        };
        Ok(CaptureSink { pacer: Pacer::new(), number: state.opened, rate, capture: self.clone() })
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Capture")
    }
}

impl PartialEq for Capture {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Capture {}

struct CaptureSink {
    pacer: Pacer,
    number: u32,
    rate: u32,
    capture: Capture,
}

impl AudioSink for CaptureSink {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn write(&mut self, samples: &[f32]) -> Result<(), NativeAudioError> {
        {
            let mut state = self.capture.lock();
            state.writes += 1;
            if state.fail_at.contains(&state.writes) {
                state.failed = true;
                return Err(NativeAudioError::Output { detail: "simulated: lost".to_owned() });
            }
            state.samples.extend_from_slice(samples);
            state.log.push((self.number, samples.len() / 2));
        }
        self.pacer.pace((samples.len() / 2) as u64);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), NativeAudioError> {
        Ok(())
    }
}

/// The device end of a [`DeviceSink`].
trait Device: Send {
    fn start(&self);
    fn stop(&self);
    /// Whether the device went away.
    fn lost(&self) -> bool;
}

/// A device that pulls from a ring through an [`OutputStage`]: WASAPI, or its
/// stand-in in tests. Nothing audible is stopped or dropped before it has been
/// faded out and the faded samples have left the device buffer.
struct DeviceSink<D: Device> {
    device: D,
    ring: Arc<SpscF32Ring>,
    transport: Arc<Transport>,
    rate: u32,
    channels: u16,
    format: DeviceFormat,
    paused: bool,
    converted: Vec<f32>,
}

fn device_ring(rate: u32, channels: u16) -> Arc<SpscF32Ring> {
    let two_seconds = (rate as usize).saturating_mul(usize::from(channels)).saturating_mul(2);
    Arc::new(SpscF32Ring::new(two_seconds.max(65_536)))
}

impl<D: Device> DeviceSink<D> {
    /// Waits for the callback to fade out and for the faded samples to leave
    /// the device: a whole buffer of silence has followed them and the first
    /// silent frame has actually been played out of the device pipeline.
    fn hold(&self) {
        if !self.transport.hold.load(Ordering::Acquire) {
            self.transport.silent.store(0, Ordering::Release);
            self.transport.silence_played.store(0, Ordering::Release);
            self.transport.hold.store(true, Ordering::Release);
        }
        // A device that no longer calls back is not waited for.
        let until = Instant::now() + HOLD_TIMEOUT;
        while !self.device.lost() && Instant::now() < until {
            let need = self.transport.buffer.load(Ordering::Relaxed) + self.rate as usize / 200;
            let silent = self.transport.silent.load(Ordering::Acquire);
            if silent >= need.max(1) {
                let deadline = self.transport.silence_played.load(Ordering::Acquire);
                let now = self.transport.origin.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                // Cover clock error and one whole device buffer of callback
                // quantization: a buffer is only captured when its callback
                // boundary comes round.
                let buffer_ns = self.transport.buffer.load(Ordering::Relaxed) as u128
                    * 1_000_000_000
                    / u128::from(self.rate.max(1));
                let margin = STOP_MARGIN.as_nanos() + buffer_ns;
                let margin = margin.min(u64::MAX as u128) as u64;
                if deadline == 0 || now >= deadline.saturating_add(margin) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn release(&self) {
        self.transport.hold.store(false, Ordering::Release);
    }
}

impl<D: Device> AudioSink for DeviceSink<D> {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_format(&self) -> &'static str {
        self.format.label()
    }

    fn fades(&self) -> bool {
        true
    }

    fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        if paused {
            self.hold();
            self.device.stop();
        } else {
            self.device.start();
            self.release();
        }
        self.paused = paused;
    }

    fn flush(&mut self) {
        if self.paused {
            self.ring.flush();
        } else {
            // Wait for the fade to leave the device pipeline, so the old audio
            // is never cut off by the new position or track.
            self.hold();
            self.ring.flush();
            self.release();
        }
    }

    fn spare_time(&self) -> Option<Duration> {
        // The queue holds two seconds: once all but full, it is left to run
        // down and then refilled in one go, so the CPU sleeps in between.
        let queued = self.queued_seconds()?;
        (!self.device.lost() && queued > QUEUE_FULL)
            .then(|| Duration::from_secs_f64(queued - QUEUE_LOW))
    }

    fn drain(&mut self, cancel: &dyn Fn() -> bool) {
        // To the last sample: a song's natural end is not faded.
        let mut shrunk = (usize::MAX, Instant::now());
        while !cancel() {
            let queued = self.ring.queued();
            if queued < shrunk.0 {
                shrunk = (queued, Instant::now());
            }
            if queued < usize::from(self.channels) || shrunk.1.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn write(&mut self, samples: &[f32]) -> Result<(), NativeAudioError> {
        let lost = || NativeAudioError::Output { detail: "output device changed".to_owned() };
        if self.device.lost() {
            return Err(lost());
        }
        let mut converted = std::mem::take(&mut self.converted);
        map_channels_into(samples, self.channels, &mut converted);
        let mut offset = 0usize;
        let mut stalled_since: Option<Instant> = None;
        while offset < converted.len() {
            if self.device.lost() {
                return Err(lost());
            }
            let pushed = self.ring.push_some(&converted[offset..]);
            if pushed > 0 {
                offset += pushed;
                stalled_since = None;
                continue;
            }
            let since = *stalled_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(2) {
                return Err(NativeAudioError::Output {
                    detail: "output device stopped consuming audio".to_owned(),
                });
            }
            // The queue holds seconds: waking often only costs power.
            std::thread::sleep(Duration::from_millis(10));
        }
        self.converted = converted;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), NativeAudioError> {
        if !self.paused {
            self.hold();
            self.device.stop();
            self.paused = true;
        }
        self.ring.flush();
        Ok(())
    }

    fn queued_seconds(&self) -> Option<f64> {
        let per_second = f64::from(self.rate) * f64::from(self.channels);
        Some(self.ring.queued() as f64 / per_second.max(1.0))
    }

    fn underruns(&self) -> u64 {
        self.transport.underruns.load(Ordering::Relaxed)
    }
}

impl<D: Device> Drop for DeviceSink<D> {
    fn drop(&mut self) {
        if !self.paused {
            // A sink dropped without finish() still fades out before the
            // device is stopped, never cutting the sound off mid-sample.
            self.hold();
            self.device.stop();
            self.paused = true;
        }
        self.ring.flush();
    }
}

/// A sound device for tests: it buffers like WASAPI (the callback fills what
/// is free, stopping keeps the client buffer) and records what the speakers
/// get. `latency` adds an output pipeline beyond the client buffer (stream
/// latency and endpoint buffer); stopping the stream cuts whatever is still in
/// that pipeline, as a real device does.
struct TestDevice {
    running: Arc<AtomicBool>,
    cut: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestDevice {
    fn open(
        capture: Capture,
        rate: u32,
        buffer: usize,
        latency: usize,
        format: DeviceFormat,
        mut stage: OutputStage,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let cut = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let (on, cut_flag, off) = (Arc::clone(&running), Arc::clone(&cut), Arc::clone(&quit));
        let thread = std::thread::Builder::new().name("test-device".to_owned());
        let thread = thread.spawn(move || {
            let period = (buffer / 2).max(1);
            let tick = Duration::from_secs_f64(period as f64 / f64::from(rate));
            let mut held = std::collections::VecDeque::<f32>::with_capacity(buffer * 2);
            let mut pipeline = std::collections::VecDeque::<f32>::with_capacity(latency * 2);
            pipeline.extend(std::iter::repeat_n(0.0, latency * 2));
            let mut due = Instant::now();
            let mut dither = TpdfDither::new();
            while !off.load(Ordering::Relaxed) {
                due += tick;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                if cut_flag.swap(false, Ordering::Relaxed) {
                    pipeline.clear();
                }
                if !on.load(Ordering::Relaxed) {
                    continue;
                }
                if latency == 0 {
                    {
                        let mut state = capture.lock();
                        for _ in 0..period * 2 {
                            state.samples.push(held.pop_front().unwrap_or(0.0));
                        }
                    }
                    let ahead = held.len() / 2;
                    let delay = Duration::from_secs_f64(ahead as f64 / f64::from(rate));
                    let mut data = vec![0.0f32; buffer * 2 - held.len()];
                    let before = stage.transport.underruns.load(Ordering::Relaxed);
                    stage.fill_at(&mut data, |value| format.encode_f32(value, &mut dither), delay);
                    let dry = stage.transport.underruns.load(Ordering::Relaxed) - before;
                    if dry > 0 {
                        capture.lock().underruns += dry;
                    }
                    held.extend(data);
                } else {
                    {
                        let mut state = capture.lock();
                        for _ in 0..period * 2 {
                            state.samples.push(pipeline.pop_front().unwrap_or(0.0));
                        }
                    }
                    for _ in 0..period * 2 {
                        pipeline.push_back(held.pop_front().unwrap_or(0.0));
                    }
                    let ahead = pipeline.len() / 2 + held.len() / 2;
                    let delay = Duration::from_secs_f64(ahead as f64 / f64::from(rate));
                    let mut data = vec![0.0f32; buffer * 2 - held.len()];
                    let before = stage.transport.underruns.load(Ordering::Relaxed);
                    stage.fill_at(&mut data, |value| format.encode_f32(value, &mut dither), delay);
                    let dry = stage.transport.underruns.load(Ordering::Relaxed) - before;
                    if dry > 0 {
                        capture.lock().underruns += dry;
                    }
                    held.extend(data);
                }
            }
        });
        Self { running, cut, quit, thread: thread.ok() }
    }
}

impl Device for TestDevice {
    fn start(&self) {
        self.running.store(true, Ordering::Relaxed);
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        self.cut.store(true, Ordering::Relaxed);
    }

    fn lost(&self) -> bool {
        false
    }
}

impl Drop for TestDevice {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Opens the configured sink. On Windows `Default` opens WASAPI via cpal; on
/// other targets `Default` is a paced null sink (build-host has no sound device).
pub fn create_sink(config: &OutputConfig) -> Result<Box<dyn AudioSink>, NativeAudioError> {
    create_sink_with_gain(config, std::sync::Arc::new(Gain::new(1.0)))
}

/// A sink whose device output is scaled by `gain` as it plays.
pub fn create_sink_with_gain(
    config: &OutputConfig,
    gain: std::sync::Arc<Gain>,
) -> Result<Box<dyn AudioSink>, NativeAudioError> {
    match config {
        OutputConfig::Null => Ok(Box::new(NullSink::new())),
        OutputConfig::TestCapture(capture) => match capture.open_device(gain) {
            Some(sink) => Ok(sink),
            None => Ok(Box::new(capture.open()?)),
        },
        OutputConfig::TestFaultAfterWrites { writes } => {
            static CONSUMED: AtomicBool = AtomicBool::new(false);
            if CONSUMED.swap(true, Ordering::SeqCst) {
                Ok(Box::new(NullSink::new()))
            } else {
                Ok(Box::new(NullSink::faulty(*writes)))
            }
        }
        OutputConfig::Default => {
            #[cfg(windows)]
            {
                Ok(Box::new(windows::open(gain)?))
            }
            #[cfg(not(windows))]
            {
                Ok(Box::new(NullSink::new()))
            }
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{
        BufferSize, ErrorKind, SampleFormat, SizedSample, Stream, StreamConfig,
        SupportedBufferSize, SupportedStreamConfig,
    };

    use super::{
        Device, DeviceFormat, DeviceSink, FormatRange, Gain, OutputFormat, OutputStage, PcmSample,
        SpscF32Ring, TpdfDither, Transport, choose_output_format, device_ring, quantize_signed,
        quantize_unsigned,
    };
    use crate::error::NativeAudioError;

    /// The cpal stream. The playback thread converts to device format and
    /// feeds an atomic SPSC ring; the real-time callback only pops samples (or
    /// writes silence on underrun) with no locks, allocation or blocking.
    pub struct CpalDevice {
        stream: Stream,
        lost: Arc<AtomicBool>,
    }

    impl Device for CpalDevice {
        fn start(&self) {
            let _ = self.stream.play();
        }

        fn stop(&self) {
            let _ = self.stream.pause();
        }

        fn lost(&self) -> bool {
            self.lost.load(Ordering::Relaxed)
        }
    }

    impl PcmSample for cpal::I24 {
        fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
            cpal::I24::new_unchecked(quantize_signed(sample, 24, dither) as i32)
        }
    }

    impl PcmSample for cpal::U24 {
        fn encode(sample: f32, dither: &mut TpdfDither) -> Self {
            cpal::U24::new_unchecked(quantize_unsigned(sample, 24, dither) as i32)
        }
    }

    fn device_format(format: SampleFormat) -> Option<DeviceFormat> {
        Some(match format {
            SampleFormat::F32 => DeviceFormat::F32,
            SampleFormat::F64 => DeviceFormat::F64,
            SampleFormat::I8 => DeviceFormat::I8,
            SampleFormat::U8 => DeviceFormat::U8,
            SampleFormat::I16 => DeviceFormat::I16,
            SampleFormat::U16 => DeviceFormat::U16,
            SampleFormat::I24 => DeviceFormat::I24,
            SampleFormat::U24 => DeviceFormat::U24,
            SampleFormat::I32 => DeviceFormat::I32,
            SampleFormat::U32 => DeviceFormat::U32,
            SampleFormat::I64 => DeviceFormat::I64,
            SampleFormat::U64 => DeviceFormat::U64,
            _ => return None,
        })
    }

    fn buffer_label(size: &SupportedBufferSize) -> String {
        match size {
            SupportedBufferSize::Range { min, max } => format!("{min}..{max}"),
            SupportedBufferSize::Unknown => "unknown".to_owned(),
        }
    }

    pub(super) fn open(gain: Arc<Gain>) -> Result<DeviceSink<CpalDevice>, NativeAudioError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| NativeAudioError::Output {
            detail: "no default output device".to_owned(),
        })?;
        let supported: SupportedStreamConfig = device.default_output_config().map_err(|err| {
            NativeAudioError::Output { detail: format!("default output config failed: {err}") }
        })?;
        let default_format =
            device_format(supported.sample_format()).ok_or_else(|| NativeAudioError::Output {
                detail: format!("unsupported device sample format {:?}", supported.sample_format()),
            })?;
        let default = OutputFormat {
            rate: supported.sample_rate(),
            channels: supported.channels(),
            format: default_format,
        };
        let ranges: Vec<FormatRange> = device
            .supported_output_configs()
            .map(|configs| {
                configs
                    .filter_map(|config| {
                        let format = device_format(config.sample_format())?;
                        Some(FormatRange {
                            min_rate: config.min_sample_rate(),
                            max_rate: config.max_sample_rate(),
                            channels: config.channels(),
                            format,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let chosen = choose_output_format(default, &ranges);
        let transport = Arc::new(Transport::default());
        let lost = Arc::new(AtomicBool::new(false));
        // Sinks are opened by the thread that writes to them.
        let writer = std::thread::current();
        let (stream, ring, final_format, selected_default) = match open_stream(
            &device,
            chosen,
            Arc::clone(&transport),
            Arc::clone(&gain),
            Arc::clone(&lost),
            writer.clone(),
        ) {
            Ok((stream, ring)) => (stream, ring, chosen, chosen == default),
            Err(error) if chosen != default => {
                crate::trace::stage(format_args!(
                    "stage=sound-output preferred failed, retrying default format ({error})"
                ));
                lost.store(false, Ordering::Relaxed);
                let (stream, ring) =
                    open_stream(&device, default, transport.clone(), gain, lost.clone(), writer)?;
                (stream, ring, default, true)
            }
            Err(error) => return Err(error),
        };
        let rate = final_format.rate;
        let channels = final_format.channels;
        let format = final_format.format;
        crate::trace::stage(format_args!(
            "stage=sound-output rate={rate} channels={channels} format={} default_rate={} default_channels={} default_format={} default_buffer={} selected={}",
            format.label(),
            default.rate,
            default.channels,
            default.format.label(),
            buffer_label(supported.buffer_size()),
            if selected_default { "default" } else { "preferred" }
        ));
        let device = CpalDevice { stream, lost };
        Ok(DeviceSink {
            device,
            ring,
            transport,
            rate,
            channels,
            format,
            paused: false,
            converted: Vec::new(),
        })
    }

    fn open_stream(
        device: &cpal::Device,
        choice: OutputFormat,
        transport: Arc<Transport>,
        gain: Arc<Gain>,
        lost: Arc<AtomicBool>,
        writer: std::thread::Thread,
    ) -> Result<(Stream, Arc<SpscF32Ring>), NativeAudioError> {
        let config = StreamConfig {
            channels: choice.channels,
            sample_rate: choice.rate,
            // The endpoint's own period gives the lowest safe latency; the
            // playback side's two-second ring absorbs writer scheduling jitter.
            buffer_size: BufferSize::Default,
        };
        let ring = device_ring(choice.rate, choice.channels);
        let stage = OutputStage::new(
            Arc::clone(&ring),
            gain,
            Arc::clone(&transport),
            choice.rate,
            choice.channels,
        );
        let lost_flag = Arc::clone(&lost);
        let transport_errors = Arc::clone(&transport);
        let err_fn = move |err: cpal::Error| {
            // Real-time error callback: record only; no allocation/printing.
            if matches!(err.kind(), ErrorKind::Xrun) {
                // A single WASAPI glitch does not invalidate the stream; keep
                // playing and count it instead of reopening and dropping queued
                // audio.
                transport_errors.underruns.fetch_add(1, Ordering::Relaxed);
                return;
            }
            lost_flag.store(true, Ordering::Relaxed);
            // The writer may be asleep on a full queue: let it see this now.
            writer.unpark();
        };
        let stream = match choice.format {
            DeviceFormat::F32 => build::<f32>(device, &config, stage, err_fn)?,
            DeviceFormat::F64 => build::<f64>(device, &config, stage, err_fn)?,
            DeviceFormat::I8 => build::<i8>(device, &config, stage, err_fn)?,
            DeviceFormat::U8 => build::<u8>(device, &config, stage, err_fn)?,
            DeviceFormat::I16 => build::<i16>(device, &config, stage, err_fn)?,
            DeviceFormat::U16 => build::<u16>(device, &config, stage, err_fn)?,
            DeviceFormat::I24 => build::<cpal::I24>(device, &config, stage, err_fn)?,
            DeviceFormat::U24 => build::<cpal::U24>(device, &config, stage, err_fn)?,
            DeviceFormat::I32 => build::<i32>(device, &config, stage, err_fn)?,
            DeviceFormat::U32 => build::<u32>(device, &config, stage, err_fn)?,
            DeviceFormat::I64 => build::<i64>(device, &config, stage, err_fn)?,
            DeviceFormat::U64 => build::<u64>(device, &config, stage, err_fn)?,
        };
        stream.play().map_err(|err| NativeAudioError::Output {
            detail: format!("could not start output stream: {err}"),
        })?;
        Ok((stream, ring))
    }

    fn build<T>(
        device: &cpal::Device,
        config: &StreamConfig,
        mut stage: OutputStage,
        err_fn: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<Stream, NativeAudioError>
    where
        T: SizedSample + PcmSample,
    {
        let mut dither = TpdfDither::new();
        let mut promoted = false;
        device
            .build_output_stream(
                *config,
                move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                    if !std::mem::replace(&mut promoted, true) {
                        ytm_os::audio_thread::raise();
                    }
                    let stamp = info.timestamp();
                    let delay = stamp.playback.saturating_duration_since(stamp.callback);
                    stage.fill_at(data, |value| T::encode(value, &mut dither), delay);
                },
                err_fn,
                None,
            )
            .map_err(|err| NativeAudioError::Output {
                detail: format!("could not build output stream: {err}"),
            })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_device_callback_passes_samples_through_bit_for_bit() {
        let ring = device_ring(48_000, 2);
        let samples: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.013).sin() * 1.2).collect();
        assert_eq!(ring.push_some(&samples), samples.len());
        let transport = Arc::new(Transport::default());
        let mut stage = OutputStage::new(ring, Arc::new(Gain::new(1.0)), transport, 48_000, 2);
        let mut out = vec![0.0f32; samples.len()];
        stage.fill(&mut out, |value| value);
        // Only the 15 ms fade in at the start differs, also above full scale.
        let faded = (48_000.0 * FADE_IN_SECONDS) as usize * 2 + 2;
        assert_eq!(out[faded..], samples[faded..]);
    }

    /// The writer may only sleep once the queue is all but full, and then no
    /// further than leaves a second and a half in it.
    #[test]
    fn the_writer_sleeps_only_on_a_full_queue() {
        let capture = super::Capture::device(48_000, 960);
        let gain = std::sync::Arc::new(super::Gain::new(1.0));
        let mut sink = capture.open_device(gain).unwrap();
        assert!(sink.spare_time().is_none());
        sink.set_paused(true);
        let second = vec![0.1f32; 96_000];
        sink.write(&second).unwrap();
        assert!(sink.spare_time().is_none());
        sink.write(&second[..(96_000 * 95) / 100]).unwrap();
        let spare = sink.spare_time().expect("a full queue").as_secs_f64();
        assert!((0.4..=0.5).contains(&spare), "{spare}");
        // A seek: the queue is empty from now on, though the device (stopped
        // here) has not stepped over the old samples yet.
        sink.flush();
        assert!(sink.spare_time().is_none());
    }

    use super::*;

    /// Peaks above full scale are cut only at the device and only after the
    /// volume; everything within full scale is the sample itself.
    #[test]
    fn the_only_clip_is_at_the_device() {
        let mut dither = TpdfDither::new();
        let mut out = |sample: f32| DeviceFormat::F32.encode_f32(sample, &mut dither);
        for sample in [0.0, 0.25, -0.999_999, 1.0, -1.0] {
            assert_eq!(out(sample).to_bits(), sample.to_bits());
        }
        assert_eq!(out(1.4), 1.0);
        assert_eq!(out(-1.4), -1.0);
        // Half volume brings the same peak back within range, whole.
        assert_eq!(out(1.4 * 0.5), 0.7);
    }

    #[test]
    fn integer_output_rounds_and_dithers_without_bias() {
        let lsb = 1.0f32 / 32_768.0;
        let run = |with_dither: bool| -> f32 {
            let ring = Arc::new(SpscF32Ring::new(65_536));
            let input = vec![0.25 * lsb; 4_800 * 2];
            assert_eq!(ring.push_some(&input), input.len());
            let gain = Arc::new(Gain::new(1.0));
            let mut stage = OutputStage::new(ring, gain, Default::default(), 48_000, 2);
            let mut data = vec![0i16; 4_800 * 2];
            if with_dither {
                let mut dither = TpdfDither::new();
                stage.fill(&mut data, |value| quantize_signed(value, 16, &mut dither) as i16);
            } else {
                stage.fill(&mut data, |value| (value.clamp(-1.0, 1.0) * 32_768.0).round() as i16);
            }
            let left: Vec<i16> = data.iter().step_by(2).copied().collect();
            let middle = &left[2_000..4_500];
            middle.iter().map(|&v| f32::from(v)).sum::<f32>() / middle.len() as f32
        };
        // A quarter LSB rounds to zero without dither; TPDF dither makes the
        // average equal the input level (0.25) with no bias.
        let plain = run(false);
        assert!(plain.abs() < 0.05, "undithered mean {plain}");
        let dithered = run(true);
        assert!((dithered - 0.25).abs() < 0.06, "dithered mean {dithered}");
        // Rounding and clamping at the edges through the shared quantiser.
        let mut dither = TpdfDither::new();
        assert_eq!(quantize_signed(1.5, 16, &mut dither), i128::from(i16::MAX));
        assert_eq!(quantize_signed(-1.5, 16, &mut dither), i128::from(i16::MIN));
        assert_eq!(quantize_signed(1.5, 32, &mut dither), i128::from(i32::MAX));
        assert_eq!(quantize_signed(-1.5, 32, &mut dither), i128::from(i32::MIN));
        assert!((32_767..=32_769).contains(&quantize_unsigned(0.0, 16, &mut dither)));
    }

    #[test]
    fn mono_downmix_keeps_out_of_phase_bass() {
        let rate = 48_000usize;
        let mut anti = Vec::with_capacity(rate * 2);
        let mut normal = Vec::with_capacity(rate * 2);
        for i in 0..rate {
            let value = 0.5 * (std::f32::consts::TAU * 60.0 * i as f32 / rate as f32).sin();
            anti.extend([value, -value]);
            normal.extend([value, value]);
        }
        let mono_anti = map_channels(&anti, 1);
        let mono_normal = map_channels(&normal, 1);
        let rms = |samples: &[f32]| {
            (samples.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / samples.len() as f64)
                .sqrt()
        };
        let expected = 0.5 / std::f64::consts::SQRT_2;
        assert!((rms(&mono_anti) - expected).abs() < 0.02, "{}", rms(&mono_anti));
        assert!((rms(&mono_normal) - expected).abs() < 0.02, "{}", rms(&mono_normal));
    }

    #[test]
    fn ring_preserves_order_wraps_and_underruns_to_zero() {
        let ring = SpscF32Ring::new(8);
        assert_eq!(ring.pop(), None);
        assert_eq!(ring.push_some(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 6);
        assert_eq!(ring.push_some(&[7.0, 8.0, 9.0, 10.0]), 2);
        let mut got = Vec::new();
        while let Some(value) = ring.pop() {
            got.push(value);
        }
        assert_eq!(got, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        assert_eq!(ring.pop(), None, "underrun yields silence via None");
        assert_eq!(ring.push_some(&[9.0, 10.0, 11.0]), 3);
        assert_eq!(ring.pop(), Some(9.0));
        assert_eq!(ring.pop(), Some(10.0));
        assert_eq!(ring.pop(), Some(11.0));
        assert_eq!(ring.pop(), None);
        assert_eq!(ring.push_some(&[1.0, 2.0]), 2);
        ring.flush();
        assert_eq!(ring.push_some(&[3.0]), 1);
        assert_eq!(ring.pop(), Some(3.0), "a flush drops only what was already there");
        assert!(ring.is_empty());
        // Many wrap-arounds keep order.
        let mut next = 0.0f32;
        for _ in 0..1000 {
            let chunk: Vec<f32> = (0..5).map(|i| next + i as f32).collect();
            next = chunk[0] + 5.0;
            assert_eq!(ring.push_some(&chunk), 5);
            for expected in chunk {
                assert_eq!(ring.pop(), Some(expected));
            }
        }
    }

    #[test]
    fn volume_change_is_heard_within_50_ms_without_a_step() {
        let ring = std::sync::Arc::new(SpscF32Ring::new(48_000 * 4));
        ring.push_some(&vec![1.0; 48_000 * 2]);
        let gain = std::sync::Arc::new(Gain::new(1.0));
        let mut stage = OutputStage::new(ring, gain.clone(), Default::default(), 48_000, 2);
        let mut buffer = vec![0.0f32; 960]; // 10 ms
        // Past the fade-in.
        stage.fill(&mut buffer, |v| v);
        stage.fill(&mut buffer, |v| v);
        stage.fill(&mut buffer, |v| v);
        assert!(buffer.iter().all(|&v| v == 1.0));
        for target in [0.0, 0.8] {
            let mut last = stage.current;
            gain.set(target);
            let mut out = Vec::new();
            for _ in 0..5 {
                stage.fill(&mut buffer, |v| v);
                out.extend_from_slice(&buffer);
            }
            for frame in out.chunks(2) {
                assert_eq!(frame[0], frame[1]);
                assert!((frame[0] - last).abs() < 0.0025, "step {last} -> {}", frame[0]);
                last = frame[0];
            }
            assert!((last - target).abs() < 1e-4, "{last} != {target}");
        }
    }

    #[test]
    fn a_hold_takes_only_the_fade_and_resume_goes_on_from_there() {
        let ring = Arc::new(SpscF32Ring::new(100_000));
        let samples: Vec<f32> = (0..30_000).map(|i| i as f32 * 1e-5).collect();
        ring.push_some(&samples);
        let transport = Arc::new(Transport::default());
        let gain = Arc::new(Gain::new(1.0));
        let mut stage = OutputStage::new(ring.clone(), gain, transport.clone(), 48_000, 1);
        let taken = || samples.len() - ring.queued();
        stage.fill(&mut vec![0.0f32; 4_800], |v| v);
        transport.hold.store(true, Ordering::Release);
        stage.fill(&mut vec![0.0f32; 4_800], |v| v);
        let held_at = taken();
        assert!(held_at.abs_diff(4_800 + 1_920) <= 1, "{held_at}");
        stage.fill(&mut vec![0.0f32; 4_800], |v| v);
        assert_eq!(taken(), held_at, "nothing is taken while held");
        transport.hold.store(false, Ordering::Release);
        let mut out = vec![0.0f32; 4_800];
        stage.fill(&mut out, |v| v);
        assert_eq!(&out[1_000..], &samples[held_at + 1_000..held_at + 4_800]);
        assert_eq!(transport.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pause_seek_underrun_and_stop_never_jump() {
        for (rate, buffer, sine) in [44_100u32, 48_000].into_iter().flat_map(|rate| {
            [128usize, 4_096]
                .into_iter()
                .flat_map(move |buffer| [true, false].map(|sine| (rate, buffer, sine)))
        }) {
            let capture = Capture::device(rate, buffer);
            let mut sink = create_sink(&OutputConfig::TestCapture(capture.clone())).unwrap();
            let mut at = 0u64;
            let mut feed = |sink: &mut Box<dyn AudioSink>, seconds: f32| {
                let frames = (seconds * rate as f32) as u64;
                let block: Vec<f32> = (at..at + frames)
                    .flat_map(|i| {
                        let t = i as f32 / rate as f32;
                        let value =
                            if sine { 0.9 * (std::f32::consts::TAU * 55.0 * t).sin() } else { 0.6 };
                        [value, value]
                    })
                    .collect();
                at += frames;
                sink.write(&block).unwrap();
            };
            let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
            feed(&mut sink, 1.5);
            wait(250);
            sink.set_paused(true);
            let paused_at = capture.frames();
            assert_eq!(capture.samples().last(), Some(&0.0), "faded out before the stop");
            wait(100);
            assert_eq!(capture.frames(), paused_at, "the device is stopped");
            sink.set_paused(false);
            wait(150);
            for _ in 0..3 {
                sink.set_paused(true);
                sink.set_paused(false);
            }
            wait(100);
            sink.flush(); // a seek, to another point of the wave
            feed(&mut sink, 0.123);
            wait(500); // runs dry
            feed(&mut sink, 0.5);
            wait(150);
            sink.finish().unwrap();
            let samples = capture.samples();
            assert_eq!(samples.last(), Some(&0.0));
            let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
            assert!(left.iter().any(|v| v.abs() > 0.55), "it sounded");
            let worst = left.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
            let limit = if sine { 0.012 } else { 0.004 };
            assert!(worst <= limit, "{rate} {buffer} sine={sine}: step {worst}");
        }
    }

    #[test]
    fn a_device_pipeline_latency_still_plays_the_fade_before_stopping() {
        for (rate, buffer, latency) in
            [(48_000u32, 480usize, 480usize), (48_000, 480, 4_800), (44_100, 441, 4_410)]
        {
            let capture = Capture::device_with_latency(rate, buffer, latency);
            let mut sink = create_sink(&OutputConfig::TestCapture(capture.clone())).unwrap();
            let mut at = 0u64;
            let mut feed = |sink: &mut Box<dyn AudioSink>, seconds: f32| {
                let frames = (seconds * rate as f32) as u64;
                let block: Vec<f32> = (at..at + frames)
                    .flat_map(|i| {
                        let t = i as f32 / rate as f32;
                        let value = 0.8 * (std::f32::consts::TAU * 55.0 * t).sin();
                        [value, value]
                    })
                    .collect();
                at += frames;
                sink.write(&block).unwrap();
            };
            let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
            feed(&mut sink, 1.5);
            wait(250);
            sink.set_paused(true);
            let paused_at = capture.frames();
            assert_eq!(capture.samples().last(), Some(&0.0), "faded out before the stop");
            wait(100);
            assert_eq!(capture.frames(), paused_at, "the device is stopped");
            sink.set_paused(false);
            wait(150);
            feed(&mut sink, 0.5);
            wait(150);
            sink.finish().unwrap();
            let samples = capture.samples();
            assert_eq!(samples.last(), Some(&0.0));
            let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
            assert!(left.iter().any(|v| v.abs() > 0.55), "it sounded");
            let worst = left.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
            assert!(worst <= 0.012, "{rate} {buffer} {latency}: step {worst}");
        }
    }

    #[test]
    fn finish_during_playback_plays_the_fade_out_of_the_pipeline() {
        let capture = Capture::device_with_latency(48_000, 480, 4_800);
        let mut sink = create_sink(&OutputConfig::TestCapture(capture.clone())).unwrap();
        let block: Vec<f32> = (0..48_000 * 2)
            .map(|i| 0.8 * (std::f32::consts::TAU * 55.0 * (i / 2) as f32 / 48_000.0).sin())
            .collect();
        sink.write(&block).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        sink.finish().unwrap();
        let samples = capture.samples();
        assert_eq!(samples.last(), Some(&0.0), "stopping cut the fade");
        let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
        assert!(left.iter().any(|v| v.abs() > 0.55), "it sounded");
        let worst = left.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(worst <= 0.012, "step {worst}");
    }

    struct StuckSink;
    impl AudioSink for StuckSink {
        fn write(&mut self, _samples: &[f32]) -> Result<(), NativeAudioError> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), NativeAudioError> {
            Ok(())
        }
        fn queued_seconds(&self) -> Option<f64> {
            Some(1.5)
        }
    }

    #[test]
    fn drain_gives_up_on_a_device_that_stops_taking_audio() {
        let start = Instant::now();
        StuckSink.drain(&|| false);
        let waited = start.elapsed();
        assert!(waited >= Duration::from_secs(2) && waited < Duration::from_secs(4), "{waited:?}");
        let start = Instant::now();
        StuckSink.drain(&|| true);
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn null_sink_paces_and_counts() {
        let mut sink = NullSink::new();
        let samples = vec![0.1f32; 960 * 2]; // 20 ms
        let start = Instant::now();
        sink.write(&samples).unwrap();
        assert!(sink.frames_written() == 960);
        // First write does not sleep; a second immediate write paces ~20 ms.
        sink.write(&samples).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(10));
        sink.finish().unwrap();
    }

    fn dft_amplitude(samples: &[f32], channels: usize, channel: usize, rate: u32, hz: f64) -> f64 {
        let frames = samples.len() / channels;
        let start = frames / 4;
        let end = frames.saturating_sub(frames / 4);
        if end <= start {
            return 0.0;
        }
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for frame in start..end {
            let value = f64::from(samples[frame * channels + channel]);
            let angle = 2.0 * std::f64::consts::PI * hz * (frame - start) as f64 / f64::from(rate);
            re += value * angle.cos();
            im += value * angle.sin();
        }
        2.0 * (re * re + im * im).sqrt() / (end - start) as f64
    }

    #[test]
    fn output_format_choice_prefers_float_at_the_device_mix_rate_and_layout() {
        let default = OutputFormat { rate: 48_000, channels: 2, format: DeviceFormat::I16 };
        let supported = [
            FormatRange {
                min_rate: 44_100,
                max_rate: 44_100,
                channels: 2,
                format: DeviceFormat::F32,
            },
            FormatRange {
                min_rate: 48_000,
                max_rate: 48_000,
                channels: 2,
                format: DeviceFormat::I32,
            },
            FormatRange {
                min_rate: 48_000,
                max_rate: 48_000,
                channels: 2,
                format: DeviceFormat::F32,
            },
            FormatRange {
                min_rate: 48_000,
                max_rate: 48_000,
                channels: 2,
                format: DeviceFormat::I16,
            },
        ];
        assert_eq!(
            choose_output_format(default, &supported),
            OutputFormat { rate: 48_000, channels: 2, format: DeviceFormat::F32 }
        );
        // A surround endpoint keeps its channel count and mix rate.
        let surround = OutputFormat { rate: 48_000, channels: 6, format: DeviceFormat::F32 };
        let surround_ranges = [
            FormatRange {
                min_rate: 44_100,
                max_rate: 44_100,
                channels: 6,
                format: DeviceFormat::F32,
            },
            FormatRange {
                min_rate: 48_000,
                max_rate: 48_000,
                channels: 6,
                format: DeviceFormat::F32,
            },
            FormatRange {
                min_rate: 48_000,
                max_rate: 48_000,
                channels: 2,
                format: DeviceFormat::F32,
            },
        ];
        assert_eq!(choose_output_format(surround, &surround_ranges), surround);
        // Channel-count fallback prefers stereo when the mix layout is absent.
        let only_stereo = [FormatRange {
            min_rate: 48_000,
            max_rate: 48_000,
            channels: 2,
            format: DeviceFormat::F32,
        }];
        assert_eq!(
            choose_output_format(surround, &only_stereo),
            OutputFormat { rate: 48_000, channels: 2, format: DeviceFormat::F32 }
        );
        // No usable list keeps the device mix format.
        assert_eq!(choose_output_format(default, &[]), default);
    }

    fn harmonic_distortion(samples: &[f64], rate: u32, hz: f64) -> f64 {
        let amplitude = |frequency: f64| {
            let (mut re, mut im) = (0.0, 0.0);
            for (frame, &value) in samples.iter().enumerate() {
                let angle = 2.0 * std::f64::consts::PI * frequency * frame as f64 / f64::from(rate);
                re += value * angle.cos();
                im += value * angle.sin();
            }
            2.0 * (re * re + im * im).sqrt() / samples.len() as f64
        };
        let fundamental = amplitude(hz);
        let harmonics: f64 = (2..=7).map(|k| amplitude(f64::from(k) * hz).powi(2)).sum();
        if fundamental == 0.0 { 0.0 } else { harmonics.sqrt() / fundamental }
    }

    #[test]
    fn integer_output_rounds_with_tpdf_dither_and_clips_without_wrapping() {
        // A constant 1.5 LSB: truncation would output 1 LSB every time, while
        // dithered rounding averages the exact value.
        let level = 1.5f32 / 32768.0;
        let mut dither = TpdfDither::new();
        let sum: f64 = (0..48_000).map(|_| quantize_signed(level, 16, &mut dither) as f64).sum();
        let mean = sum / 48_000.0;
        assert!((mean - 1.5).abs() < 0.05, "mean {mean}");
        // Out-of-range input saturates instead of wrapping or turning into a
        // huge value; non-finite input becomes silence.
        let mut dither = TpdfDither::new();
        assert_eq!(quantize_signed(1.5, 16, &mut dither), 32767);
        assert_eq!(quantize_signed(-1.5, 16, &mut dither), -32768);
        assert_eq!(quantize_signed(f32::NAN, 16, &mut dither), 0);
        assert_eq!(quantize_signed(f32::INFINITY, 16, &mut dither), 0);
        // A very quiet sine keeps far less harmonic distortion than plain
        // truncation produces.
        let rate = 48_000u32;
        let hz = 1_000.0;
        let frames = 24_000usize;
        let amplitude = 10f64.powf(-70.0 / 20.0) as f32;
        let signal: Vec<f32> = (0..frames)
            .map(|i| amplitude * (std::f32::consts::TAU * hz as f32 * i as f32 / rate as f32).sin())
            .collect();
        let mut dither = TpdfDither::new();
        let dithered: Vec<f64> =
            signal.iter().map(|&value| quantize_signed(value, 16, &mut dither) as f64).collect();
        let truncated: Vec<f64> =
            signal.iter().map(|&value| (value * 32768.0).trunc() as f64).collect();
        let dithered_thd = harmonic_distortion(&dithered, rate, hz);
        let truncated_thd = harmonic_distortion(&truncated, rate, hz);
        assert!(dithered_thd < 0.02, "dithered THD {dithered_thd}");
        assert!(
            dithered_thd < truncated_thd / 5.0,
            "dithered THD {dithered_thd} vs truncated {truncated_thd}"
        );
        // The float path stays bit-transparent within full scale.
        let mut dither = TpdfDither::new();
        for value in [0.0f32, -0.0, 0.25, 1.0, -1.0] {
            let out = DeviceFormat::F32.encode_f32(value, &mut dither);
            assert_eq!(out.to_bits(), value.to_bits());
        }
    }

    #[test]
    fn output_path_keeps_the_audio_band_for_stereo_mono_and_surround_devices() {
        for rate in [44_100u32, 48_000] {
            let frames = (rate / 2) as usize;
            for format in [DeviceFormat::F32, DeviceFormat::I16] {
                for channels in [1u16, 2, 6] {
                    for hz in [20.0, 60.0, 120.0, 1_000.0, 20_000.0] {
                        let mut input = Vec::with_capacity(frames * 2);
                        for i in 0..frames {
                            let phase = std::f32::consts::TAU * hz as f32 * i as f32 / rate as f32;
                            input.push(0.5 * phase.sin());
                            input.push(0.25 * phase.sin());
                        }
                        let mapped = map_channels(&input, channels);
                        let ring = SpscF32Ring::new(mapped.len() + 8);
                        assert_eq!(ring.push_some(&mapped), mapped.len());
                        let gain = Arc::new(Gain::new(1.0));
                        let mut stage =
                            OutputStage::new(Arc::new(ring), gain, Arc::default(), rate, channels);
                        let mut out = vec![0.0f32; mapped.len()];
                        let mut dither = TpdfDither::new();
                        let chunk = usize::from(channels) * 960;
                        for part in out.chunks_mut(chunk) {
                            stage.fill_at(
                                part,
                                |value| format.encode_f32(value, &mut dither),
                                Duration::ZERO,
                            );
                        }
                        let left = dft_amplitude(&out, usize::from(channels), 0, rate, hz);
                        let wanted_left = if channels == 1 { 0.375 } else { 0.5 };
                        let context = format!("{rate} {format:?} {channels}ch {hz} Hz");
                        assert!(
                            (left - wanted_left).abs() < 0.01,
                            "{context}: left {left:.4} want {wanted_left}"
                        );
                        if channels == 2 {
                            let right = dft_amplitude(&out, usize::from(channels), 1, rate, hz);
                            assert!((right - 0.25).abs() < 0.01, "{context}: right {right:.4}");
                        }
                        if channels == 6 {
                            let right = dft_amplitude(&out, usize::from(channels), 1, rate, hz);
                            assert!((right - 0.25).abs() < 0.01, "{context}: right {right:.4}");
                            for channel in 2..6 {
                                let silence =
                                    dft_amplitude(&out, usize::from(channels), channel, rate, hz);
                                assert!(
                                    silence < 0.002,
                                    "{context}: extra channel {channel} got {silence:.5}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn capture_device_with_an_i16_format_keeps_level_and_bounds() {
        let capture = Capture::device_with_format(48_000, 960, DeviceFormat::I16);
        let mut sink = create_sink(&OutputConfig::TestCapture(capture.clone())).unwrap();
        assert_eq!(sink.sample_format(), "i16");
        let frames = 24_000usize;
        let block: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let value = 0.5 * (std::f32::consts::TAU * 60.0 * i as f32 / 48_000.0).sin();
                [value, value]
            })
            .collect();
        sink.write(&block).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while capture.frames() < frames && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        sink.finish().unwrap();
        let samples = capture.samples();
        assert!(samples.iter().all(|value| value.abs() <= 1.0));
        let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
        let amplitude = dft_amplitude(&left, 1, 0, 48_000, 60.0);
        assert!((amplitude - 0.5).abs() < 0.02, "60 Hz amplitude {amplitude:.4}");
    }

    #[test]
    fn flush_plays_the_fade_out_of_the_pipeline_before_new_audio() {
        for (rate, buffer, latency) in
            [(48_000u32, 480usize, 4_800usize), (44_100, 441, 4_410), (48_000, 4_096, 4_800)]
        {
            let capture = Capture::device_with_latency(rate, buffer, latency);
            let mut sink = create_sink(&OutputConfig::TestCapture(capture.clone())).unwrap();
            let mut at = 0u64;
            let mut feed = |sink: &mut Box<dyn AudioSink>, hz: f32, seconds: f32| {
                let frames = (seconds * rate as f32) as u64;
                let block: Vec<f32> = (at..at + frames)
                    .flat_map(|i| {
                        let t = i as f32 / rate as f32;
                        let value = 0.8 * (std::f32::consts::TAU * hz * t).sin();
                        [value, value]
                    })
                    .collect();
                at += frames;
                sink.write(&block).unwrap();
            };
            feed(&mut sink, 55.0, 1.5);
            std::thread::sleep(Duration::from_millis(250));
            sink.flush(); // a seek to another point or track
            assert_eq!(
                capture.samples().last(),
                Some(&0.0),
                "{rate} {buffer} {latency}: flush cut the fade before it played"
            );
            feed(&mut sink, 80.0, 0.5);
            std::thread::sleep(Duration::from_millis(250));
            sink.finish().unwrap();
            let samples = capture.samples();
            assert_eq!(samples.last(), Some(&0.0));
            let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
            assert!(left.iter().any(|v| v.abs() > 0.55), "it sounded");
            let worst = left.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
            assert!(worst <= 0.012, "{rate} {buffer} {latency}: step {worst}");
        }
    }

    #[test]
    fn dropping_a_sink_during_playback_fades_and_stops_it() {
        for (buffer, latency) in [(480usize, 4_800usize), (4_096, 4_800)] {
            let capture = Capture::device_with_latency(48_000, buffer, latency);
            {
                let mut sink = create_sink(&OutputConfig::TestCapture(capture.clone())).unwrap();
                let block: Vec<f32> = (0..48_000 * 2)
                    .map(|i| 0.8 * (std::f32::consts::TAU * 55.0 * (i / 2) as f32 / 48_000.0).sin())
                    .collect();
                sink.write(&block).unwrap();
                std::thread::sleep(Duration::from_millis(250));
            }
            let samples = capture.samples();
            assert_eq!(samples.last(), Some(&0.0), "{buffer} {latency}: dropping cut the fade");
            let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
            assert!(left.iter().any(|v| v.abs() > 0.55), "it sounded");
            let worst = left.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
            assert!(worst <= 0.012, "{buffer} {latency}: step {worst}");
        }
    }
}

#[cfg(test)]
mod level_tests {
    use super::*;
    use ytm_core::volume::volume_gain;

    fn stage(gain: f32, input: &[f32]) -> (OutputStage, Arc<Gain>) {
        let ring = Arc::new(SpscF32Ring::new(input.len() * 2));
        ring.push_some(input);
        let gain = Arc::new(Gain::new(gain));
        let stage = OutputStage::new(ring, Arc::clone(&gain), Arc::default(), 48_000, 2);
        (stage, gain)
    }

    /// What comes out after the fade-in, for a signal of this peak level.
    fn run(volume: u8, level: f32) -> (Vec<f32>, Vec<f32>) {
        let input: Vec<f32> = (0..9_600)
            .map(|i| level * (i as f32 * 0.13).sin() * if i % 2 == 0 { 1.0 } else { 0.9 })
            .collect();
        let (mut stage, _) = stage(volume_gain(volume), &input);
        let mut out = vec![0.0; input.len()];
        stage.fill(&mut out, |v| v);
        (input[4_000..].to_vec(), out[4_000..].to_vec())
    }

    #[test]
    fn full_volume_is_bit_transparent_even_above_full_scale() {
        for level in [0.1, 1.0, 1.3] {
            let (input, out) = run(100, level);
            assert!(input.iter().zip(&out).all(|(a, b)| a.to_bits() == b.to_bits()), "{level}");
        }
    }

    #[test]
    fn output_is_input_times_the_volume_at_every_level() {
        for volume in [10, 25, 50, 75, 100] {
            for db in [-20.0f32, -12.0, -6.0, -3.0, 0.0, 2.0] {
                let (input, out) = run(volume, 10f32.powf(db / 20.0));
                for (a, b) in input.iter().zip(&out) {
                    let want = a * volume_gain(volume);
                    assert!((b - want).abs() <= want.abs() * 1e-6, "{volume} {db}: {b} {want}");
                }
            }
        }
    }

    #[test]
    fn a_volume_change_slides_for_fifteen_milliseconds() {
        let input = vec![0.5f32; 19_200];
        let (mut stage, gain) = stage(1.0, &input);
        let mut out = vec![0.0; 4_000];
        stage.fill(&mut out, |v| v);
        // A small change takes as long as a large one.
        for target in [0.9f32, 0.0] {
            let from = stage.current;
            gain.set(target);
            let mut out = vec![0.0; 4_000];
            stage.fill(&mut out, |v| v);
            let left: Vec<f32> = out.chunks(2).map(|frame| frame[0]).collect();
            let largest = 0.5 * (from - target) / 720.0;
            assert!(left.windows(2).all(|p| (p[0] - p[1]).abs() <= largest * 1.01));
            assert!((left[360] - 0.25 * (from + target)).abs() < largest * 2.0, "{}", left[360]);
            assert_eq!(left[1_000], 0.5 * target);
        }
    }
}
