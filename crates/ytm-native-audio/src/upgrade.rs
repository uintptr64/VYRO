//! Raising a song that plays in normal quality to its Premium stream without a
//! break. A background thread ([`prepare`]) asks the resolver for the better
//! stream, opens it a little ahead of the playing position and hands it to the
//! playback thread, which lines the two decoded signals up ([`align`]) and
//! fades from one to the other. It is the same play: nothing but the decoder
//! changes. Every failure leaves the song as it was.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::decode::{DecodedAudio, StreamDecoder};
use crate::engine::{PlaybackControl, Shared, prepare_playback};
use crate::http::with_cancel_token;
use crate::resolver::{ResolvedStream, validate_media_url};

/// Not worth it, or not safe, with less of the song left.
const MIN_LEFT: Duration = Duration::from_secs(20);
/// How far ahead of the playing position the second stream is opened.
const LEAD_SECONDS: f64 = 3.0;
/// Audio of it decoded before it is offered.
const HEAD_SECONDS: f64 = 2.0;
/// Opening the stream, seeking and decoding the head may take this long; on a
/// slower network the song stays as it is.
const SLOW: Duration = Duration::from_millis(1500);
/// The longest wait before the request: a song skipped at once asks nothing.
const SETTLE: Duration = Duration::from_secs(2);

/// Largest offset looked for between the two decoders, in frames (100 ms).
pub(crate) const MAX_LAG: usize = 4_800;
/// Frames compared.
pub(crate) const WINDOW: usize = 8_192;
/// Length of the fade (30 ms at 48 kHz).
pub(crate) const FADE: usize = 1_440;
/// Both signals this quiet may be swapped without lining them up.
pub(crate) const QUIET: f32 = 0.003;
/// The least likeness that counts as the same audio at the same moment.
const CERTAIN: f32 = 0.9;
/// Decimation of the first, coarse search.
const STEP: usize = 8;

/// The better stream, decoded and ready to take over.
pub(crate) struct Candidate {
    pub stream: ResolvedStream,
    pub decoder: StreamDecoder,
    /// Interleaved stereo from frame `start` of the song, at `rate`.
    pub buffer: VecDeque<f32>,
    pub eof: bool,
    pub start: u64,
    pub rate: u32,
    /// The upgrade is no longer wanted. Does not stop the media reads: once the
    /// stream plays it must go on.
    pub cancel: Arc<AtomicBool>,
    pub asked: Instant,
}

impl Candidate {
    /// Decodes up to `packets` packets while fewer than `frames` are held.
    /// `false`: the stream failed.
    pub fn decode_to(&mut self, frames: usize, packets: usize) -> bool {
        for _ in 0..packets {
            if self.eof || self.buffer.len() >= frames * 2 {
                break;
            }
            match self.decoder.decode_next() {
                Ok(DecodedAudio::Pcm(samples)) => self.buffer.extend(samples),
                Ok(DecodedAudio::EndOfStream) => self.eof = true,
                Err(_) => return false,
            }
        }
        true
    }
}

/// The mean of the two channels of `count` frames from frame `from`.
pub(crate) fn mono(samples: &VecDeque<f32>, from: usize, count: usize) -> Vec<f32> {
    samples
        .range((from * 2).min(samples.len())..((from + count) * 2).min(samples.len()))
        .copied()
        .collect::<Vec<_>>()
        .chunks_exact(2)
        .map(|frame| (frame[0] + frame[1]) * 0.5)
        .collect()
}

pub(crate) fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|v| v * v).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

/// Normalised correlation; 0 when either side is silent.
fn likeness(a: &[f32], b: &[f32]) -> f32 {
    let (mut ab, mut aa, mut bb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa * bb > 0.0 { ab / (aa * bb).sqrt() } else { 0.0 }
}

/// The best place for `old` in `new` among `offsets`; of equally good ones
/// (a periodic signal) the one nearest `centre`.
fn best(
    old: &[f32],
    new: &[f32],
    offsets: std::ops::RangeInclusive<usize>,
    centre: usize,
) -> usize {
    let score = |at: usize| {
        let end = (at + old.len()).min(new.len());
        likeness(old, &new[at.min(end)..end])
            - 0.002 * at.abs_diff(centre) as f32 / centre.max(1) as f32
    };
    let mut found = (centre, f32::MIN);
    for at in offsets {
        let value = score(at);
        if value > found.1 {
            found = (at, value);
        }
    }
    found.0
}

/// Where `old` ([`WINDOW`] frames) is found in `new` (which starts [`MAX_LAG`]
/// frames earlier and ends as much later), when that is certain: the same audio
/// at the same loudness.
pub(crate) fn align(old: &[f32], new: &[f32]) -> Option<usize> {
    if new.len() < old.len() + 2 * MAX_LAG || rms(old) < QUIET {
        return None;
    }
    let thin = |s: &[f32]| -> Vec<f32> {
        s.chunks_exact(STEP).map(|c| c.iter().sum::<f32>() / STEP as f32).collect()
    };
    let coarse = best(&thin(old), &thin(new), 0..=2 * MAX_LAG / STEP, MAX_LAG / STEP) * STEP;
    let near = coarse.saturating_sub(STEP)..=(coarse + STEP).min(2 * MAX_LAG);
    let at = best(old, new, near, MAX_LAG);
    let found = &new[at..at + old.len()];
    // Within 1 dB.
    let ratio = rms(found) / rms(old);
    (likeness(old, found) >= CERTAIN && (0.89..=1.12).contains(&ratio)).then_some(at)
}

/// Waits unless cancelled; `false` then.
fn pause_for(time: Duration, cancel: &AtomicBool) -> bool {
    let until = Instant::now() + time;
    while Instant::now() < until && !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(20).min(time));
    }
    !cancel.load(Ordering::Relaxed)
}

/// The background half of an upgrade of `playing`.
pub(crate) fn prepare(
    shared: &Arc<Shared>,
    control: &PlaybackControl,
    playing: &ResolvedStream,
    cancel: &Arc<AtomicBool>,
) {
    let video_id = &playing.video_id;
    let wanted = || {
        let slot = shared.next_slot();
        // Never a third decoder next to a prepared next song.
        !cancel.load(Ordering::Relaxed)
            && !control.stopped()
            && slot.item.is_none()
            && slot.taken.is_none()
    };
    let Some(end) = playing.duration_ms.map(Duration::from_millis) else { return };
    let left =
        |shared: &Shared| end.saturating_sub(Duration::from_millis(shared.metrics().position_ms()));
    if !pause_for(shared.preload_delay().min(SETTLE), cancel)
        || !wanted()
        || left(shared) < MIN_LEFT
    {
        return;
    }
    while control.seeking() {
        if !pause_for(Duration::from_millis(100), cancel) {
            return;
        }
    }
    shared.set_preparing(playing, true, cancel);
    let asked = Instant::now();
    let found = shared.upgrade_stream(video_id, cancel).and_then(|mut stream| {
        if !wanted() || validate_media_url(&stream.url, shared.allow_loopback()).is_err() {
            return None;
        }
        // The same recording: the same level for both.
        stream.audio.loudness_db = playing.audio.loudness_db;
        ytm_log::info!("premium upgrade: address after {} ms", asked.elapsed().as_millis());
        open(shared, control, stream, cancel, end, asked)
    });
    match found {
        Some(candidate) if wanted() => shared.offer_upgrade(candidate),
        _ => {
            if wanted() {
                ytm_log::info!(
                    "premium upgrade: not used after {} ms",
                    asked.elapsed().as_millis()
                );
            }
            shared.set_preparing(playing, false, cancel);
        }
    }
}

fn open(
    shared: &Arc<Shared>,
    control: &PlaybackControl,
    stream: ResolvedStream,
    cancel: &Arc<AtomicBool>,
    end: Duration,
    asked: Instant,
) -> Option<Candidate> {
    let stop = Arc::new(AtomicBool::new(false));
    control.also_stop(Arc::clone(&stop));
    with_cancel_token(Some(Arc::clone(&stop)), || {
        let started = Instant::now();
        let prepared = match prepare_playback(shared, &stream, stop) {
            Ok(prepared) => prepared,
            Err(error) => {
                shared.upgrade_failed(&stream.video_id, &error);
                return None;
            }
        };
        let mut decoder = prepared.decoder;
        let rate = shared.output_rate();
        decoder.set_output_rate(rate);
        let position = shared.metrics().position_ms() as f64 / 1000.0;
        if end.as_secs_f64() - position < MIN_LEFT.as_secs_f64() {
            return None;
        }
        let from = (position + LEAD_SECONDS - 0.5).max(0.0);
        let from = decoder.seek(from).ok()?;
        let mut candidate = Candidate {
            stream,
            decoder,
            buffer: VecDeque::new(),
            eof: false,
            start: (from * f64::from(rate)).round() as u64,
            rate,
            cancel: Arc::clone(cancel),
            asked,
        };
        let head = (HEAD_SECONDS * f64::from(rate)) as usize;
        while !candidate.eof && candidate.buffer.len() < head * 2 {
            if started.elapsed() > SLOW
                || cancel.load(Ordering::Relaxed)
                || !candidate.decode_to(head, 1)
            {
                return None;
            }
        }
        Some(candidate)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: u64, frames: usize) -> Vec<f32> {
        let mut state = seed | 1;
        let mut low = 0.0;
        (0..frames)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                // Mostly low frequencies, as music is.
                low = 0.9 * low + 0.1 * ((state % 2000) as f32 / 1000.0 - 1.0);
                low
            })
            .collect()
    }

    #[test]
    fn a_shifted_copy_is_found_to_the_sample() {
        let song = noise(7, 40_000);
        let old = &song[10_000..10_000 + WINDOW];
        for lag in [-3_001isize, -40, 0, 1, 577, 4_799] {
            // `new` is `song` delayed by `lag`, with a little coding noise.
            let grain = noise(9, WINDOW + 2 * MAX_LAG);
            let new: Vec<f32> = (0..WINDOW + 2 * MAX_LAG)
                .map(|i| {
                    let at = (10_000 - MAX_LAG + i) as isize - lag;
                    song[at as usize] + 0.03 * grain[i]
                })
                .collect();
            assert_eq!(align(old, &new), Some((MAX_LAG as isize + lag) as usize), "{lag}");
        }
    }

    #[test]
    fn other_audio_silence_and_another_level_are_not_certain() {
        let old = noise(1, WINDOW);
        assert_eq!(align(&old, &noise(2, WINDOW + 2 * MAX_LAG)), None);
        assert_eq!(align(&vec![0.0; WINDOW], &vec![0.0; WINDOW + 2 * MAX_LAG]), None);
        let song = noise(3, WINDOW + 2 * MAX_LAG);
        let louder: Vec<f32> = song.iter().map(|v| v * 1.5).collect();
        assert_eq!(align(&song[MAX_LAG..MAX_LAG + WINDOW], &louder), None);
    }

    #[test]
    fn a_steady_tone_takes_the_nearest_match() {
        let tone: Vec<f32> =
            (0..WINDOW + 2 * MAX_LAG).map(|i| 0.5 * (i as f32 * 0.0576).sin()).collect();
        let at = align(&tone[MAX_LAG..MAX_LAG + WINDOW], &tone).unwrap();
        assert!(at.abs_diff(MAX_LAG) <= 1, "{at}");
    }
}
