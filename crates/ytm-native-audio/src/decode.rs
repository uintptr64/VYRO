//! Demuxing and decoding to stereo `f32` PCM at the output's rate.
//!
//! * AAC-LC (MP4) is decoded by Symphonia.
//! * Opus (WebM) packets are demuxed by Symphonia's Matroska reader and decoded
//!   by `rusty-opus` (Symphonia 0.5 has no Opus decoder).
//! * Output is stereo interleaved f32, 48 kHz unless [`StreamDecoder::set_output_rate`]
//!   asks for the device's rate; [`crate::resample`] runs only when that differs
//!   from the audio's own rate.
//! * Encoder delay and padding are trimmed: the Opus pre-skip and the WebM
//!   `DiscardPadding` (which Symphonia drops), the MP4 edit list and `iTunSMPB`.

use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use rusty_opus::OpusDecoder;
use rusty_opus::multistream::{ChannelLayout, OpusMSDecoder};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{
    CODEC_TYPE_AAC, CODEC_TYPE_OPUS, Decoder as SymphoniaDecoder, DecoderOptions,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::error::NativeAudioError;
use crate::hls::HlsSource;
use crate::mp4;
use crate::resample::{Frame, Resampler};
use crate::source::{RangeStats, RangedSource};

/// Runs a third-party parser/codec call behind a panic boundary: malformed
/// containers must become typed decode errors, never crash the app or trip the
/// global crash hook. The panic hook is suppressed on this thread only while
/// the guarded call runs.
fn guard_parser<T>(label: &'static str, f: impl FnOnce() -> T) -> Result<T, NativeAudioError> {
    let _suppress = ytm_core::suppress_panic_hook();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(_) => Err(NativeAudioError::Decode {
            detail: format!("{label} rejected malformed container"),
        }),
    }
}

/// Decoded audio event.
pub enum DecodedAudio {
    /// Stereo interleaved f32 samples at the output rate.
    Pcm(Vec<f32>),
    /// End of the audio track.
    EndOfStream,
}

enum CodecState {
    Aac(Box<dyn SymphoniaDecoder>),
    Opus { decoder: OpusDecoderState, channels: usize, gain: f32, order: ChannelOrder },
}

enum OpusDecoderState {
    Mono(OpusDecoder),
    Surround(OpusMSDecoder),
}

impl OpusDecoderState {
    fn decode(
        &mut self,
        packet: &[u8],
        frame_size: usize,
        out: &mut [f32],
    ) -> Result<usize, rusty_opus::Error> {
        match self {
            Self::Mono(decoder) => decoder.decode(packet, frame_size, out),
            Self::Surround(decoder) => decoder.decode(packet, frame_size, out),
        }
    }
}

/// Channel order of interleaved surround samples.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChannelOrder {
    /// WAVE/Matroska order: FL FR FC LFE BL BR ...
    Wave,
    /// Opus mapping-family-1 (Vorbis) order: FL FC FR BL BR LFE ...
    Vorbis,
}

/// Bytes kept from the end of what was read, to find the end padding.
const TAIL_BYTES: usize = 96 * 1024;

/// Remembers the last bytes the demuxer read.
struct Tap {
    inner: Box<dyn MediaSource>,
    recent: Arc<Mutex<Vec<u8>>>,
}

impl Read for Tap {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        let mut recent = self.recent.lock().unwrap_or_else(|p| p.into_inner());
        recent.extend_from_slice(&buf[..read]);
        if recent.len() > 2 * TAIL_BYTES {
            let drop = recent.len() - TAIL_BYTES;
            recent.drain(..drop);
        }
        Ok(read)
    }
}

impl Seek for Tap {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.recent.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.inner.seek(pos)
    }
}

impl MediaSource for Tap {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }
    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

/// The `DiscardPadding` of the block group whose block ends with `packet`,
/// in frames at 48 kHz.
fn discard_padding(read: &[u8], packet: &[u8]) -> u64 {
    if packet.is_empty() || packet.len() >= read.len() {
        return 0;
    }
    let found = (0..=read.len() - packet.len())
        .rev()
        .find(|&at| read[at] == packet[0] && read[at..at + packet.len()] == *packet);
    let Some(at) = found else { return 0 };
    let after = &read[at + packet.len()..];
    let [0x75, 0xA2, first, rest @ ..] = after else { return 0 };
    // The size is an EBML number: its length is in the leading zeros.
    let width = first.leading_zeros() as usize;
    if width > 7 || rest.len() < width {
        return 0;
    }
    let size = rest[..width]
        .iter()
        .fold(u64::from(*first) & (0x7F >> width), |n, &byte| (n << 8) | u64::from(byte));
    let value = &rest[width..];
    let size = usize::try_from(size).unwrap_or(usize::MAX);
    if size == 0 || size > 8 || value.len() < size || value[0] & 0x80 != 0 {
        return 0;
    }
    let nanos = value[..size].iter().fold(0u64, |n, &byte| (n << 8) | u64::from(byte));
    // At most one Opus packet (120 ms).
    (nanos.min(120_000_000) * 48 + 500_000) / 1_000_000
}

/// Streaming decoder over a [`RangedSource`].
pub struct StreamDecoder {
    format: Box<dyn FormatReader>,
    segments: Option<Segments>,
    /// The stream is live: no seeking and no fixed length.
    live: bool,
    hint: Hint,
    track_id: u32,
    codec_params: symphonia::core::codecs::CodecParameters,
    codec: CodecState,
    source_failure: Arc<Mutex<Option<NativeAudioError>>>,
    stats: Arc<Mutex<RangeStats>>,
    resampler: Resampler,
    output_rate: u32,
    /// Encoder delay in source frames.
    delay: u64,
    /// Length of the audio in source frames, when the container states it.
    length: Option<u64>,
    /// Source frames still to be thrown away (delay or seek pre-roll).
    discard: u64,
    /// Source frames still to be played.
    remaining: u64,
    flushed: bool,
    /// Bytes last read from the source.
    recent: Arc<Mutex<Vec<u8>>>,
    /// Opus only: the newest packet's audio and data, held back until it is
    /// known whether it was the last one.
    held: Option<(Vec<Frame>, Box<[u8]>)>,
    /// The Opus decoder's output, reused.
    scratch: Vec<f32>,
}

/// A fragmented MP4 with an index. Symphonia reads every fragment of a file it
/// may seek in, when opening it: hours of audio would be downloaded before the
/// first sound. So it is shown a stream that cannot seek, which begins at the
/// fragment wanted.
struct Segments {
    source: Arc<Mutex<RangedSource>>,
    index: Arc<mp4::SegmentIndex>,
}

/// The header of the file, then the file from one fragment on.
struct Parts {
    source: Arc<Mutex<RangedSource>>,
    index: Arc<mp4::SegmentIndex>,
    from: u64,
    pos: u64,
}

impl Read for Parts {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let init = &self.index.init;
        let count = if let Some(rest) = init.get(self.pos as usize..).filter(|r| !r.is_empty()) {
            let count = rest.len().min(out.len());
            out[..count].copy_from_slice(&rest[..count]);
            count
        } else {
            let mut source = self.source.lock().unwrap_or_else(|p| p.into_inner());
            source.seek(SeekFrom::Start(self.from + self.pos - init.len() as u64))?;
            source.read(out)?
        };
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for Parts {
    fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

impl MediaSource for Parts {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

impl Segments {
    fn starting_at(&self, part: usize) -> Box<dyn MediaSource> {
        Box::new(Parts {
            source: Arc::clone(&self.source),
            index: Arc::clone(&self.index),
            from: self.index.parts[part].1,
            pos: 0,
        })
    }

    /// The last fragment starting at or before `seconds`.
    fn part_at(&self, seconds: f64) -> usize {
        self.index.parts.partition_point(|&(start, _)| start <= seconds).saturating_sub(1)
    }
}

/// Opens the container on `source`.
fn probe(
    source: Box<dyn MediaSource>,
    hint: &Hint,
    recent: &Arc<Mutex<Vec<u8>>>,
    failure: &Arc<Mutex<Option<NativeAudioError>>>,
) -> Result<Box<dyn FormatReader>, NativeAudioError> {
    let mss = MediaSourceStream::new(
        Box::new(Tap { inner: source, recent: Arc::clone(recent) }),
        MediaSourceStreamOptions { buffer_len: 64 * 1024 },
    );
    let probed_result = guard_parser("probe", move || {
        symphonia::default::get_probe().format(
            hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
    });
    match probed_result {
        Ok(Ok(probed)) => Ok(probed.format),
        Ok(Err(err)) => Err(map_symphonia_error(failure, || format!("probe failed: {err}"))),
        Err(error) => Err(error),
    }
}

/// Audio decoded before a seek target so the codec has converged when it is
/// reached (Opus asks for 80 ms).
const SEEK_PREROLL_SECONDS: f64 = 0.08;

impl StreamDecoder {
    /// Probes the container and prepares the audio decoder.
    pub fn open(
        source: RangedSource,
        source_failure: Arc<Mutex<Option<NativeAudioError>>>,
        stats: Arc<Mutex<RangeStats>>,
        mime_hint: Option<&str>,
    ) -> Result<Self, NativeAudioError> {
        let mut hint = Hint::new();
        if let Some(mime) = mime_hint {
            if let Some((_, subtype)) = mime.split_once('/') {
                let subtype = subtype.split(';').next().unwrap_or("").trim();
                match subtype {
                    "webm" | "mkv" => {
                        let _ = hint.with_extension("webm");
                    }
                    "mp4" | "m4a" => {
                        let _ = hint.with_extension("m4a");
                    }
                    _ => {}
                }
            }
            let _ = hint.mime_type(mime.split(';').next().unwrap_or(mime).trim());
        }
        let head = source.head();
        let recent = Arc::new(Mutex::new(Vec::new()));
        let mut source = source;
        let index = mime_hint
            .is_some_and(|mime| mime.contains("mp4") || mime.contains("m4a"))
            .then(|| mp4::segment_index(&mut source))
            .flatten();
        let (segments, source): (_, Box<dyn MediaSource>) = match index {
            Some(index) => {
                let segments =
                    Segments { source: Arc::new(Mutex::new(source)), index: Arc::new(index) };
                let start = segments.starting_at(0);
                (Some(segments), start)
            }
            None => {
                source.seek(SeekFrom::Start(0)).map_err(|err| {
                    map_symphonia_error(&source_failure, || format!("rewind failed: {err}"))
                })?;
                (None, Box::new(source))
            }
        };
        let format = probe(source, &hint, &recent, &source_failure)?;
        Self::from_format(format, segments, hint, recent, head, source_failure, stats, false)
    }

    /// Probes an HLS live stream. The container (fMP4 or ADTS) is discovered
    /// from the first emitted bytes; seeking is unavailable.
    pub(crate) fn open_hls(
        source: HlsSource,
        source_failure: Arc<Mutex<Option<NativeAudioError>>>,
        stats: Arc<Mutex<RangeStats>>,
    ) -> Result<Self, NativeAudioError> {
        let head = source.head();
        let recent = Arc::new(Mutex::new(Vec::new()));
        let hint = Hint::new();
        let format = probe(Box::new(source), &hint, &recent, &source_failure)?;
        Self::from_format(format, None, hint, recent, head, source_failure, stats, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_format(
        format: Box<dyn FormatReader>,
        segments: Option<Segments>,
        hint: Hint,
        recent: Arc<Mutex<Vec<u8>>>,
        head: Arc<Mutex<Vec<u8>>>,
        source_failure: Arc<Mutex<Option<NativeAudioError>>>,
        stats: Arc<Mutex<RangeStats>>,
        live: bool,
    ) -> Result<Self, NativeAudioError> {
        let track = format
            .tracks()
            .iter()
            .find(|track| matches!(track.codec_params.codec, CODEC_TYPE_AAC | CODEC_TYPE_OPUS))
            .ok_or_else(|| NativeAudioError::Decode {
                detail: "container has no AAC or Opus audio track".to_owned(),
            })?;
        let track_id = track.id;
        let codec_params = track.codec_params.clone();
        let codec = build_codec(&codec_params)?;
        let sample_rate = match &codec {
            CodecState::Opus { .. } => 48_000,
            CodecState::Aac(_) => codec_params.sample_rate.unwrap_or(44_100),
        };
        let (delay, length) = match &codec {
            CodecState::Opus { .. } => (u64::from(opus_pre_skip(&codec_params)), None),
            CodecState::Aac(_) => {
                let head = head.lock().unwrap_or_else(|p| p.into_inner());
                match mp4::edit_list(&head) {
                    Some(edit) => {
                        let scale = u128::from(edit.timescale.max(1));
                        let rate = u128::from(sample_rate);
                        // Never trim more than a second: a longer edit is not priming.
                        let delay = ((u128::from(edit.media_time).saturating_mul(rate) / scale)
                            .min(rate)) as u64;
                        let length = if live {
                            None
                        } else {
                            edit.duration_media.map(|media| {
                                let samples = u128::from(media).saturating_mul(rate) / scale;
                                u64::try_from(samples).unwrap_or(u64::MAX)
                            })
                        };
                        (delay, length)
                    }
                    None => match mp4::itunes_gapless(&head) {
                        Some((priming, length)) => (
                            priming.min(u64::from(sample_rate)),
                            if live { None } else { Some(length) },
                        ),
                        None => (0, None),
                    },
                }
            }
        };
        Ok(Self {
            segments,
            live,
            hint,
            format,
            track_id,
            codec_params,
            codec,
            source_failure,
            stats,
            resampler: Resampler::new(sample_rate, 48_000),
            output_rate: 48_000,
            delay,
            length,
            discard: delay,
            remaining: length.unwrap_or(u64::MAX),
            flushed: false,
            recent,
            held: None,
            scratch: Vec::new(),
        })
    }

    /// Whether this decoder is playing a live stream (no seeking, no length).
    pub fn is_live(&self) -> bool {
        self.live
    }

    /// Sets the rate of the decoded PCM (the output device's rate).
    pub fn set_output_rate(&mut self, rate: u32) {
        if rate != self.output_rate {
            self.output_rate = rate;
            self.resampler = Resampler::new(self.resampler.in_rate(), rate);
        }
    }

    /// Source transfer counters.
    pub fn stats(&self) -> RangeStats {
        *self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Decodes the next audio packet into stereo PCM.
    pub fn decode_next(&mut self) -> Result<DecodedAudio, NativeAudioError> {
        loop {
            let packet_result = guard_parser("demux", || self.format.next_packet());
            let packet = match packet_result {
                Ok(Ok(packet)) => packet,
                Ok(Err(SymphoniaError::IoError(err)))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof
                        || err.kind() == std::io::ErrorKind::ConnectionAborted =>
                {
                    if err.kind() == std::io::ErrorKind::ConnectionAborted {
                        return Err(NativeAudioError::Cancelled);
                    }
                    if let Some(last) = self.release_last() {
                        return Ok(last);
                    }
                    return Ok(self.finish());
                }
                Ok(Err(err)) => {
                    return Err(map_symphonia_error(&self.source_failure, || {
                        format!("demux error: {err}")
                    }));
                }
                Err(error) => return Err(error),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let pcm = match &mut self.codec {
                CodecState::Aac(decoder) => {
                    let decode_result = guard_parser("aac decode", || {
                        let decoded = decoder.decode(&packet)?;
                        let spec = *decoded.spec();
                        let frames = decoded.frames() as u64;
                        let mut samples = SampleBuffer::<f32>::new(frames, spec);
                        samples.copy_interleaved_ref(decoded);
                        Ok::<_, SymphoniaError>((spec.rate, spec.channels.count().max(1), samples))
                    });
                    let (rate, channels, samples) = match decode_result {
                        Ok(Ok(value)) => value,
                        Ok(Err(err)) => {
                            return Err(NativeAudioError::Decode {
                                detail: format!("AAC decode error: {err}"),
                            });
                        }
                        Err(error) => return Err(error),
                    };
                    if rate != self.resampler.in_rate() {
                        self.resampler = Resampler::new(rate, self.output_rate);
                    }
                    interleave_to_stereo(samples.samples(), channels)
                }
                CodecState::Opus { decoder, channels, gain, order } => {
                    let channels = *channels;
                    let gain = *gain;
                    let order = *order;
                    // Opus packets are at most 120 ms (5760 samples at 48 kHz);
                    // rusty-opus treats `frame_size` as a capacity. The buffer
                    // is kept between packets.
                    let out = &mut self.scratch;
                    out.resize(5760 * channels, 0.0);
                    let decode_result =
                        guard_parser("opus decode", || decoder.decode(&packet.data, 5760, out));
                    let frames = match decode_result {
                        Ok(Ok(frames)) => frames,
                        Ok(Err(err)) => {
                            return Err(NativeAudioError::Decode {
                                detail: format!("Opus decode error: {err}"),
                            });
                        }
                        Err(error) => return Err(error),
                    };
                    let frames = frames.min(5760);
                    let samples = &out[..frames * channels];
                    interleave_to_stereo_ordered(samples, channels, gain, order)
                }
            };
            let mut pcm = pcm;
            let skip = self.discard.min(pcm.len() as u64);
            pcm.drain(..skip as usize);
            self.discard -= skip;
            pcm.truncate(usize::try_from(self.remaining).unwrap_or(usize::MAX));
            self.remaining -= pcm.len() as u64;
            if matches!(self.codec, CodecState::Opus { .. }) {
                let Some((previous, _)) = self.held.replace((pcm, packet.data)) else {
                    continue;
                };
                pcm = previous;
            }
            let pcm = self.resampler.process(pcm);
            if pcm.is_empty() {
                continue;
            }
            return Ok(DecodedAudio::Pcm(flatten(pcm)));
        }
    }

    /// The held last packet without its padding.
    fn release_last(&mut self) -> Option<DecodedAudio> {
        let (mut pcm, data) = self.held.take()?;
        let padding =
            discard_padding(&self.recent.lock().unwrap_or_else(|p| p.into_inner()), &data);
        pcm.truncate(pcm.len().saturating_sub(padding as usize));
        let pcm = self.resampler.process(pcm);
        (!pcm.is_empty()).then(|| DecodedAudio::Pcm(flatten(pcm)))
    }

    /// Hands out the resampler's tail once, then reports the end.
    fn finish(&mut self) -> DecodedAudio {
        if !self.flushed {
            self.flushed = true;
            let tail = self.resampler.flush();
            if !tail.is_empty() {
                return DecodedAudio::Pcm(flatten(tail));
            }
        }
        DecodedAudio::EndOfStream
    }

    /// The container's own seek; returns the time it landed on.
    fn seek_in_container(&mut self, from: f64) -> Result<f64, NativeAudioError> {
        let whole = from.floor() as u64;
        let frac = from - whole as f64;
        let seek_result = guard_parser("seek", || {
            self.format.seek(
                SeekMode::Accurate,
                SeekTo::Time { time: Time::new(whole, frac), track_id: Some(self.track_id) },
            )
        });
        let seeked = match seek_result {
            Ok(Ok(seeked)) => seeked,
            Ok(Err(err)) => {
                return Err(map_symphonia_error(&self.source_failure, || {
                    format!("seek failed: {err}")
                }));
            }
            Err(error) => return Err(error),
        };
        let actual = self
            .codec_params
            .time_base
            .map(|tb| {
                let time = tb.calc_time(seeked.actual_ts);
                time.seconds as f64 + time.frac
            })
            .unwrap_or(from);
        Ok(actual)
    }

    /// Seeks to `seconds` (accurate container seek, then decoder reset).
    pub fn seek(&mut self, seconds: f64) -> Result<f64, NativeAudioError> {
        if self.live {
            return Err(NativeAudioError::Unsupported {
                detail: "live streams cannot be seeked".to_owned(),
            });
        }
        let seconds = seconds.max(0.0);
        let rate = f64::from(self.resampler.in_rate());
        // Media time runs ahead of playback time by the encoder delay.
        let target = seconds + self.delay as f64 / rate;
        let from = (target - SEEK_PREROLL_SECONDS).max(0.0);
        // An earlier failed read must not be blamed for this seek.
        self.source_failure.lock().unwrap_or_else(|p| p.into_inner()).take();
        let actual = if let Some(segments) = &self.segments {
            let part = segments.part_at(from);
            self.format =
                probe(segments.starting_at(part), &self.hint, &self.recent, &self.source_failure)?;
            self.recent.lock().unwrap_or_else(|p| p.into_inner()).clear();
            // Decoded from the fragment's start; what precedes is discarded.
            segments.index.parts[part].0
        } else {
            self.seek_in_container(from)?
        };
        // Rebuild the decoder so codec state does not leak across the seek.
        self.codec = build_codec(&self.codec_params)?;
        self.discard = ((target - actual).max(0.0) * rate).round() as u64;
        let played = (seconds.max(actual - self.delay as f64 / rate) * rate) as u64;
        self.remaining = self.length.map_or(u64::MAX, |length| length.saturating_sub(played));
        self.flushed = false;
        self.held = None;
        let source_rate = match &self.codec {
            CodecState::Opus { .. } => 48_000,
            CodecState::Aac(_) => self.codec_params.sample_rate.unwrap_or(44_100),
        };
        self.resampler = Resampler::new(source_rate, self.output_rate);
        Ok(seconds.max(actual - self.delay as f64 / rate))
    }
}

fn flatten(frames: Vec<Frame>) -> Vec<f32> {
    let mut flat = Vec::with_capacity(frames.len() * 2);
    for (left, right) in frames {
        flat.push(left);
        flat.push(right);
    }
    flat
}

fn build_codec(
    params: &symphonia::core::codecs::CodecParameters,
) -> Result<CodecState, NativeAudioError> {
    match params.codec {
        CODEC_TYPE_AAC => {
            let decoder_result = guard_parser("aac decoder", || {
                symphonia::default::get_codecs().make(params, &DecoderOptions::default())
            });
            let decoder = match decoder_result {
                Ok(Ok(decoder)) => decoder,
                Ok(Err(err)) => {
                    return Err(NativeAudioError::Decode {
                        detail: format!("could not create AAC decoder: {err}"),
                    });
                }
                Err(error) => return Err(error),
            };
            Ok(CodecState::Aac(decoder))
        }
        CODEC_TYPE_OPUS => {
            let head = opus_head_extra(params);
            let head_channels = head
                .and_then(|extra| (extra.len() >= 10).then_some(extra[9] as usize))
                .filter(|count| (1..=255).contains(count));
            let container_channels = params
                .channels
                .map(|channels| channels.count())
                .filter(|count| (1..=8).contains(count));
            // RFC 7845: the OpusHead channel count is authoritative; a container
            // may omit it or state it differently (Matroska defaults to 1 when
            // Channels is absent), which would silently collapse stereo to mono.
            let channels = head_channels.or(container_channels).unwrap_or(2);
            let gain = opus_output_gain(params);
            let layout = head.and_then(opus_layout);
            if channels <= 2 {
                let identity = layout.as_ref().is_none_or(|(layout, _)| {
                    layout.nb_channels <= 2
                        && layout.mapping.iter().enumerate().all(|(i, &m)| m as usize == i)
                });
                if identity {
                    let decoder = OpusDecoder::new(48_000, channels).map_err(|err| {
                        NativeAudioError::Decode {
                            detail: format!("could not create Opus decoder: {err}"),
                        }
                    })?;
                    return Ok(CodecState::Opus {
                        decoder: OpusDecoderState::Mono(decoder),
                        channels,
                        gain,
                        order: ChannelOrder::Wave,
                    });
                }
                let (layout, _) = layout.unwrap_or_else(|| {
                    (
                        ChannelLayout::surround(channels, 1).unwrap_or_else(|_| unreachable!()),
                        ChannelOrder::Vorbis,
                    )
                });
                let count = layout.nb_channels;
                let decoder = OpusMSDecoder::with_layout(48_000, layout).map_err(|err| {
                    NativeAudioError::Decode {
                        detail: format!("could not create Opus surround decoder: {err}"),
                    }
                })?;
                return Ok(CodecState::Opus {
                    decoder: OpusDecoderState::Surround(decoder),
                    channels: count,
                    gain,
                    order: ChannelOrder::Vorbis,
                });
            }
            if channels > 8 {
                return Err(NativeAudioError::Decode {
                    detail: format!("unsupported Opus channel count {channels}"),
                });
            }
            let (layout, order) = match layout {
                Some(value) => value,
                None => (
                    ChannelLayout::surround(channels, 1).map_err(|err| {
                        NativeAudioError::Decode {
                            detail: format!("could not create Opus channel layout: {err}"),
                        }
                    })?,
                    ChannelOrder::Vorbis,
                ),
            };
            let count = layout.nb_channels;
            let decoder = OpusMSDecoder::with_layout(48_000, layout).map_err(|err| {
                NativeAudioError::Decode {
                    detail: format!("could not create Opus surround decoder: {err}"),
                }
            })?;
            Ok(CodecState::Opus {
                decoder: OpusDecoderState::Surround(decoder),
                channels: count,
                gain,
                order,
            })
        }
        other => Err(NativeAudioError::Decode { detail: format!("unsupported codec {other:?}") }),
    }
}

fn opus_head_extra(params: &symphonia::core::codecs::CodecParameters) -> Option<&[u8]> {
    let extra = params.extra_data.as_deref()?;
    (extra.len() >= 10 && &extra[..8] == b"OpusHead").then_some(extra)
}

fn opus_layout(extra: &[u8]) -> Option<(ChannelLayout, ChannelOrder)> {
    if extra.len() < 19 {
        return None;
    }
    let family = extra[18];
    if family == 0 {
        return None;
    }
    let layout = ChannelLayout::from_opus_head(extra).ok()?;
    let order = if family == 1 {
        ChannelOrder::Vorbis
    } else {
        // Family 255 is application-defined: use Vorbis order when its mapping
        // is the standard one, otherwise assume WAVE order.
        let standard = ChannelLayout::surround(layout.nb_channels, 1).ok().map(|l| l.mapping);
        if standard.as_deref() == Some(layout.mapping.as_slice()) {
            ChannelOrder::Vorbis
        } else {
            ChannelOrder::Wave
        }
    };
    Some((layout, order))
}

fn opus_output_gain(params: &symphonia::core::codecs::CodecParameters) -> f32 {
    let Some(extra) = opus_head_extra(params) else {
        return 1.0;
    };
    if extra.len() < 18 {
        return 1.0;
    }
    // RFC 7845: signed Q7.8 dB output gain.
    let q8 = i16::from_le_bytes([extra[16], extra[17]]);
    if q8 == 0 {
        return 1.0;
    }
    let gain = 10.0f32.powf(f32::from(q8) / 256.0 / 20.0);
    if gain.is_finite() && gain > 0.0 { gain } else { 1.0 }
}

fn opus_pre_skip(params: &symphonia::core::codecs::CodecParameters) -> u32 {
    let Some(extra) = opus_head_extra(params) else {
        return 0;
    };
    if extra.len() >= 12 { u16::from_le_bytes([extra[10], extra[11]]) as u32 } else { 0 }
}

fn map_symphonia_error(
    failure: &Arc<Mutex<Option<NativeAudioError>>>,
    fallback: impl FnOnce() -> String,
) -> NativeAudioError {
    let recorded = failure.lock().unwrap_or_else(|p| p.into_inner()).clone();
    match recorded {
        Some(error) => error,
        None => NativeAudioError::Decode { detail: fallback() },
    }
}

/// Converts interleaved samples with `channels` channels to stereo frame pairs
/// (WAVE channel order).
fn interleave_to_stereo(samples: &[f32], channels: usize) -> Vec<(f32, f32)> {
    interleave_to_stereo_ordered(samples, channels, 1.0, ChannelOrder::Wave)
}

/// Converts interleaved samples to stereo, applying `gain` and downmixing
/// surround channels according to `order`.
fn interleave_to_stereo_ordered(
    samples: &[f32],
    channels: usize,
    gain: f32,
    order: ChannelOrder,
) -> Vec<Frame> {
    match channels {
        0 => Vec::new(),
        1 => samples
            .iter()
            .map(|&sample| {
                let value = sample * gain;
                (value, value)
            })
            .collect(),
        2 => samples.chunks_exact(2).map(|pair| (pair[0] * gain, pair[1] * gain)).collect(),
        count => {
            samples.chunks_exact(count).map(|frame| downmix_frame(frame, gain, order)).collect()
        }
    }
}

fn downmix_frame(frame: &[f32], gain: f32, order: ChannelOrder) -> Frame {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let count = frame.len();
    let both = |left: &mut f32, right: &mut f32, index: usize| {
        let value = frame[index] * gain * HALF;
        *left += value;
        *right += value;
    };
    let (left, right) = match (order, count) {
        // WAVE/Matroska order: FL FR FC LFE BL BR ...
        (ChannelOrder::Wave, 3) => {
            let (mut l, mut r) = (frame[0] * gain, frame[1] * gain);
            both(&mut l, &mut r, 2);
            (l, r)
        }
        (ChannelOrder::Wave, 4) => {
            (frame[0] * gain + frame[2] * gain * HALF, frame[1] * gain + frame[3] * gain * HALF)
        }
        (ChannelOrder::Wave, 5) => {
            let (mut l, mut r) = (frame[0] * gain, frame[1] * gain);
            both(&mut l, &mut r, 2);
            l += frame[3] * gain * HALF;
            r += frame[4] * gain * HALF;
            (l, r)
        }
        (ChannelOrder::Wave, 6) => {
            let (mut l, mut r) = (frame[0] * gain, frame[1] * gain);
            both(&mut l, &mut r, 2);
            both(&mut l, &mut r, 3);
            l += frame[4] * gain * HALF;
            r += frame[5] * gain * HALF;
            (l, r)
        }
        (ChannelOrder::Wave, 7) => {
            let (mut l, mut r) = (frame[0] * gain, frame[1] * gain);
            both(&mut l, &mut r, 2);
            both(&mut l, &mut r, 3);
            both(&mut l, &mut r, 4);
            l += frame[5] * gain * HALF;
            r += frame[6] * gain * HALF;
            (l, r)
        }
        (ChannelOrder::Wave, 8) => {
            let (mut l, mut r) = (frame[0] * gain, frame[1] * gain);
            both(&mut l, &mut r, 2);
            both(&mut l, &mut r, 3);
            l += frame[4] * gain * HALF;
            r += frame[5] * gain * HALF;
            l += frame[6] * gain * HALF;
            r += frame[7] * gain * HALF;
            (l, r)
        }
        // Opus mapping family 1 (Vorbis) order: FL FC FR BL BR LFE.
        (ChannelOrder::Vorbis, 3) => {
            let (mut l, mut r) = (frame[0] * gain, frame[2] * gain);
            both(&mut l, &mut r, 1);
            (l, r)
        }
        (ChannelOrder::Vorbis, 4) => {
            (frame[0] * gain + frame[2] * gain * HALF, frame[1] * gain + frame[3] * gain * HALF)
        }
        (ChannelOrder::Vorbis, 5) => {
            let (mut l, mut r) = (frame[0] * gain, frame[2] * gain);
            both(&mut l, &mut r, 1);
            l += frame[3] * gain * HALF;
            r += frame[4] * gain * HALF;
            (l, r)
        }
        (ChannelOrder::Vorbis, 6) => {
            let (mut l, mut r) = (frame[0] * gain, frame[2] * gain);
            both(&mut l, &mut r, 1);
            l += frame[3] * gain * HALF;
            r += frame[4] * gain * HALF;
            both(&mut l, &mut r, 5);
            (l, r)
        }
        (ChannelOrder::Vorbis, 7) => {
            let (mut l, mut r) = (frame[0] * gain, frame[2] * gain);
            both(&mut l, &mut r, 1);
            l += frame[3] * gain * HALF;
            r += frame[4] * gain * HALF;
            both(&mut l, &mut r, 5);
            both(&mut l, &mut r, 6);
            (l, r)
        }
        (ChannelOrder::Vorbis, 8) => {
            let (mut l, mut r) = (frame[0] * gain, frame[2] * gain);
            both(&mut l, &mut r, 1);
            l += frame[3] * gain * HALF;
            r += frame[4] * gain * HALF;
            l += frame[5] * gain * HALF;
            r += frame[6] * gain * HALF;
            both(&mut l, &mut r, 7);
            (l, r)
        }
        _ => {
            let (mut l, mut r) = (frame[0] * gain, frame[1] * gain);
            for index in 2..count {
                both(&mut l, &mut r, index);
            }
            (l, r)
        }
    };
    let clean = |value: f32| {
        if value.is_finite() { value } else { 0.0 }
    };
    (clean(left), clean(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_conversion_handles_mono_and_stereo() {
        let mono = interleave_to_stereo(&[0.1, 0.2], 1);
        assert_eq!(mono, vec![(0.1, 0.1), (0.2, 0.2)]);
        let stereo = interleave_to_stereo(&[0.1, 0.2, 0.3, 0.4], 2);
        assert_eq!(stereo, vec![(0.1, 0.2), (0.3, 0.4)]);
    }

    #[test]
    fn surround_keeps_the_centre_lfe_and_front_level() {
        const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
        // WAVE 5.1: FL FR FC LFE BL BR.
        let centre = interleave_to_stereo(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0], 6);
        assert!((centre[0].0 - HALF).abs() < 1e-6 && centre[0].0 == centre[0].1);
        let lfe = interleave_to_stereo(&[0.0, 0.0, 0.0, 0.5, 0.0, 0.0], 6);
        assert!((lfe[0].0 - 0.5 * HALF).abs() < 1e-6, "{:?}", lfe[0]);
        let front = interleave_to_stereo(&[0.5, 0.25, 0.0, 0.0, 0.0, 0.0], 6);
        assert!((front[0].0 - 0.5).abs() < 1e-6 && (front[0].1 - 0.25).abs() < 1e-6);
        // Nothing is clipped: the sum is passed on as it is.
        let full = interleave_to_stereo(&[1.0; 6], 6);
        assert!((full[0].0 - (1.0 + 3.0 * HALF)).abs() < 1e-5, "{:?}", full[0]);
        // Opus/Vorbis 5.1: FL FC FR BL BR LFE.
        let vorbis_lfe = interleave_to_stereo_ordered(
            &[0.0, 0.0, 0.0, 0.0, 0.0, 0.5],
            6,
            1.0,
            ChannelOrder::Vorbis,
        );
        assert!((vorbis_lfe[0].0 - 0.5 * HALF).abs() < 1e-6, "{:?}", vorbis_lfe[0]);
    }

    #[test]
    fn opus_head_gain_is_parsed_from_q7_8_db() {
        let mut extra = b"OpusHead".to_vec();
        extra.extend([1, 2]);
        extra.extend(312u16.to_le_bytes());
        extra.extend(48_000u32.to_le_bytes());
        extra.extend((-1536i16).to_le_bytes()); // -6 dB
        extra.push(0);
        let mut params = symphonia::core::codecs::CodecParameters::new();
        params.with_extra_data(extra.into_boxed_slice());
        let gain = opus_output_gain(&params);
        let want = 10f32.powf(-6.0 / 20.0);
        assert!((gain - want).abs() < 0.001, "{gain}");
        assert_eq!(opus_pre_skip(&params), 312);
    }
}
