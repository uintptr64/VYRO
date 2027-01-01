//! The playback thread's loop. One output stream stays open while one track
//! hands over to the next: the current track is decoded some seconds ahead, the
//! next one arrives with its first seconds already decoded, and
//! [`crate::transition`] says how they join.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::decode::{DecodedAudio, StreamDecoder};
use crate::engine::{PlaybackControl, Shared};
use crate::error::NativeAudioError;
use crate::loudness::{TrackLoudness, TrackNormalizer};
use crate::mix;
use crate::resolver::ResolvedStream;
use crate::sink::{AudioSink, create_sink_with_gain};
use crate::stretch::TimeStretch;
use crate::transition::{self, Mode, Plan, TAIL_SECONDS, WINDOWS_PER_SECOND};
use crate::upgrade::{self, Candidate, FADE, MAX_LAG, QUIET, WINDOW};

/// Frames written at a time (20 ms at 48 kHz).
const BLOCK: usize = 960;
/// Decoded audio kept ahead of the output when a transition is wanted.
const LOOKAHEAD_SECONDS: u32 = TAIL_SECONDS + 1;
/// How often the position is published while playing. Every publish copies the
/// whole state, queue included, to each subscriber and wakes the window.
const PUBLISH_EVERY: Duration = Duration::from_millis(500);
/// Ramp used when a running overlap has to be given up.
const ABORT_SECONDS: f32 = 0.03;
/// Failures of the output in a row before giving up; the waits between the
/// tries double from 25 ms, about 1.5 s in all.
const OUTPUT_TRIES: u32 = 6;

/// An opened decoder for a track, with the first seconds of audio when it was
/// prepared to follow another one.
pub(crate) struct PreparedPlayback {
    pub stream: ResolvedStream,
    pub decoder: StreamDecoder,
    /// Stops this track's media reads.
    pub stop: Arc<AtomicBool>,
    /// Interleaved stereo from the start of the track, at `head_rate`.
    pub head: Vec<f32>,
    pub head_rate: u32,
    pub head_eof: bool,
    /// This track's loudness measurement and boost gain.
    pub normalizer: TrackNormalizer,
    /// The completed measurement has been put in the shared cache.
    pub cached_loudness: bool,
    /// It follows the current track on the same album.
    pub same_album: bool,
}

impl PreparedPlayback {
    pub fn new(
        stream: ResolvedStream,
        decoder: StreamDecoder,
        stop: Arc<AtomicBool>,
        cached: Option<TrackLoudness>,
    ) -> Self {
        let cached_loudness = cached.is_some();
        Self {
            stream,
            decoder,
            stop,
            head: Vec::new(),
            head_rate: 48_000,
            head_eof: false,
            normalizer: TrackNormalizer::with_cached(48_000, cached),
            cached_loudness,
            same_album: false,
        }
    }

    /// Decodes a bounded prefix before the first sound so a short track is
    /// measured exactly and a long one starts with a useful estimate and a
    /// filled head buffer. Decode errors are left for playback to report.
    pub fn preanalyze(
        &mut self,
        rate: u32,
        max_frames: usize,
        budget: Duration,
    ) -> Result<(), NativeAudioError> {
        if rate != self.head_rate {
            self.decoder.set_output_rate(rate);
            self.head_rate = rate;
            self.normalizer.reset_rate(rate);
        }
        let deadline = Instant::now() + budget;
        while !self.head_eof && self.head.len() < max_frames * 2 {
            if self.stop.load(Ordering::Relaxed) {
                return Err(NativeAudioError::Cancelled);
            }
            match self.decoder.decode_next() {
                Ok(DecodedAudio::Pcm(samples)) => {
                    self.normalizer.feed(&samples);
                    self.head.extend(samples);
                }
                Ok(DecodedAudio::EndOfStream) => {
                    self.head_eof = true;
                    self.normalizer.finish();
                    break;
                }
                Err(error) => {
                    if self.stop.load(Ordering::Relaxed) {
                        return Err(error);
                    }
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }

    /// Decodes until the head holds `frames` frames at `rate`.
    pub fn fill_head(&mut self, rate: u32, frames: usize) -> Result<(), NativeAudioError> {
        if rate != self.head_rate {
            self.decoder.set_output_rate(rate);
            if !self.head.is_empty() {
                if !self.decoder.is_live() {
                    self.decoder.seek(0.0)?;
                }
                self.head.clear();
                self.head_eof = false;
            }
            self.normalizer.reset_rate(rate);
            self.head_rate = rate;
        }
        while !self.head_eof && self.head.len() < frames * 2 {
            match self.decoder.decode_next()? {
                DecodedAudio::Pcm(samples) => {
                    self.normalizer.feed(&samples);
                    self.head.extend(samples);
                }
                DecodedAudio::EndOfStream => {
                    self.head_eof = true;
                    if !self.stream.is_live {
                        self.normalizer.finish();
                    }
                }
            }
        }
        Ok(())
    }
}

/// The next track, between the worker (which prepares and withdraws it) and the
/// playback thread (which plays into it).
#[derive(Default)]
pub(crate) struct NextSlot {
    /// Ready and not being looked at.
    pub item: Option<PreparedPlayback>,
    /// Video id of the track the playback thread holds.
    pub taken: Option<String>,
    /// Changes when what was offered is withdrawn.
    pub epoch: u64,
}

/// The midpoint of a join was reached: the next track is now the current one.
pub(crate) struct Advance {
    pub stream: ResolvedStream,
    pub position_ms: u64,
    /// To be stored in [`PlaybackControl::acknowledge`].
    pub number: u64,
}

struct Deck {
    decoder: StreamDecoder,
    stream: ResolvedStream,
    buffer: VecDeque<f32>,
    eof: bool,
    normalizer: TrackNormalizer,
    cached_loudness: bool,
}

impl Deck {
    fn decode(&mut self) -> Result<(), NativeAudioError> {
        match self.decoder.decode_next()? {
            DecodedAudio::Pcm(samples) => {
                self.normalizer.feed(&samples);
                self.buffer.extend(samples);
            }
            DecodedAudio::EndOfStream => {
                self.eof = true;
                // A live stream has no whole: what was heard is only a part.
                if !self.stream.is_live {
                    self.normalizer.finish();
                }
            }
        }
        Ok(())
    }
}

impl From<Candidate> for Deck {
    fn from(next: Candidate) -> Self {
        let rate = next.rate;
        Self {
            decoder: next.decoder,
            stream: next.stream,
            buffer: next.buffer,
            eof: next.eof,
            normalizer: TrackNormalizer::new(rate),
            cached_loudness: false,
        }
    }
}

/// A join in progress (lengths in frames).
struct Join {
    overlap: usize,
    done: usize,
    /// Samples of the next head already used.
    used: usize,
    switched: bool,
    /// How far the curves are pulled towards equal gain (see [`mix::bend`]).
    bend: f32,
}

/// The change to a better stream of the same song, under way.
struct Swap {
    deck: Deck,
    done: usize,
}

/// Blocks a ready stream is tried for before it is given up (about 10 s).
const UPGRADE_BLOCKS: u32 = 500;
/// Blocks between two tries to line the streams up.
const ALIGN_EVERY: u32 = 12;

struct Player<'a> {
    shared: &'a Shared,
    control: &'a PlaybackControl,
    advance: &'a dyn Fn(Advance),
    main: Deck,
    next: Option<(PreparedPlayback, u64)>,
    join: Option<Join>,
    base_ms: u64,
    frames: u64,
    rate: u32,
    /// Playback speed currently applied, and its live time-stretcher.
    speed: f32,
    stretch: TimeStretch,
    advances: u64,
    /// A better stream waiting to be lined up, and the blocks it has waited.
    candidate: Option<(Candidate, u32)>,
    swap: Option<Swap>,
    upgraded: &'a dyn Fn(ResolvedStream),
    /// Reused buffer for scaling the incoming crossfade head.
    scratch: Vec<f32>,
    /// The song and gain last written to the log.
    logged: Option<(String, f32)>,
}

/// Plays `prepared`, and whatever the slot offers to follow it, until the last
/// one ends, fails or is stopped.
pub(crate) fn run(
    shared: &Shared,
    prepared: PreparedPlayback,
    control: &PlaybackControl,
    start_ms: u64,
    advance: &dyn Fn(Advance),
    upgraded: &dyn Fn(ResolvedStream),
) -> Result<(), NativeAudioError> {
    let mut sink = create_sink_with_gain(&shared.output, control.gain())?;
    let rate = sink.rate().max(1);
    shared.set_output_rate(rate);
    let PreparedPlayback {
        mut decoder,
        stream,
        head,
        head_rate,
        head_eof,
        mut normalizer,
        cached_loudness,
        ..
    } = prepared;
    decoder.set_output_rate(rate);
    normalizer.reset_rate(rate);
    let live = stream.is_live;
    let mut main =
        Deck { decoder, stream, buffer: VecDeque::new(), eof: false, normalizer, cached_loudness };
    let mut base_ms = if live { 0 } else { start_ms };
    if live {
        if head_rate == rate {
            main.buffer = head.into();
            main.eof = head_eof;
        }
    } else if start_ms > 0 || (!head.is_empty() && head_rate != rate) {
        let actual = match main.decoder.seek(start_ms as f64 / 1000.0) {
            Ok(actual) => actual,
            Err(error) => {
                let _ = sink.finish();
                return Err(error);
            }
        };
        base_ms = (actual.max(0.0) * 1000.0) as u64;
        main.normalizer.seek_to((actual.max(0.0) * f64::from(rate)).round() as u64);
        shared.metrics().set_position_ms(base_ms);
    } else {
        main.buffer = head.into();
        main.eof = head_eof;
    }
    let speed = shared.speed();
    let mut player = Player {
        shared,
        control,
        advance,
        main,
        next: None,
        join: None,
        base_ms,
        frames: 0,
        rate,
        speed,
        stretch: TimeStretch::new(rate, speed),
        advances: 0,
        candidate: None,
        swap: None,
        upgraded,
        scratch: Vec::new(),
        logged: None,
    };
    if start_ms > 0 {
        let held = player.shared.held_gain.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some((id, basis)) = held
            && id == player.main.stream.video_id
        {
            player.main.normalizer.hold(shared.loudness(), basis, rate);
        }
    }
    let result = player.play(&mut sink);
    let _ = sink.finish();
    player.give_back();
    result
}

impl Player<'_> {
    fn play(&mut self, sink: &mut Box<dyn AudioSink>) -> Result<(), NativeAudioError> {
        let mut block: Vec<f32> = Vec::with_capacity(BLOCK * 2);
        let mut failures = 0u32;
        let mut published: Option<Instant> = None;
        let mut sink_paused = false;
        // When the output will have played all it was given.
        let mut runs_out: Option<Instant> = None;
        self.control.set_player();
        self.refresh_loudness();
        self.main.normalizer.snap_gain();
        loop {
            if self.control.stopped() {
                return Err(NativeAudioError::Cancelled);
            }
            self.stretch.set_speech(self.main.stream.audio.episode);
            let speed = self.shared.speed();
            if (speed - self.speed).abs() > 1e-6 {
                self.speed = speed;
                self.stretch.set_speed(speed);
            }
            if let Some(seek_ms) = self.control.take_seek() {
                self.seek(seek_ms)?;
                self.shared.metrics().set_position_ms(seek_ms);
                sink.flush();
                runs_out = None;
            }
            if self.control.is_paused() {
                sink.set_paused(true);
                sink_paused = true;
                runs_out = None;
                // Each pause or sleep may lose the device again.
                failures = 0;
                self.control.wait_while_paused();
                continue;
            }
            if sink_paused {
                sink.set_paused(false);
                sink_paused = false;
            }

            self.refresh_loudness();
            // A withdrawn overlap leaves a last ramp to write first.
            if !self.update_next(&mut block) {
                if let Err(error) = self.fill() {
                    return Err(if self.control.stopped() {
                        NativeAudioError::Cancelled
                    } else {
                        error
                    });
                }
                self.refresh_loudness();
                self.plan();
                self.line_up();
                self.refresh_loudness();
                if !self.next_block(&mut block) {
                    if self.main.eof && self.main.buffer.is_empty() && self.join.is_none() {
                        // Flush the stretcher's held tail before draining.
                        let tail = self.stretch.flush();
                        if !tail.is_empty() {
                            if !self.write(sink, &tail, 0, &mut failures)? {
                                continue;
                            }
                            let volume = self.control.volume_gain();
                            let mut tail = tail;
                            for sample in tail.iter_mut() {
                                *sample *= volume;
                            }
                            self.shared.metrics().record_pcm(&tail);
                            self.shared.metrics().set_position_ms(self.position_ms());
                            self.shared.publish_state();
                        }
                        // Let the queued audio play out; a seek or pause
                        // meanwhile takes over, stop and skip cut it off.
                        let control = self.control;
                        sink.drain(&|| {
                            control.stopped() || control.seek_pending() || control.is_paused()
                        });
                        if control.stopped() {
                            return Err(NativeAudioError::Cancelled);
                        }
                        if control.seek_pending() || control.is_paused() {
                            if !control.has_seek() {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            continue;
                        }
                        return Ok(());
                    }
                    continue;
                }
            }
            if self.control.stopped() {
                return Err(NativeAudioError::Cancelled);
            }
            // Speed is applied after mixing/joining, in media time, so all
            // position and transition accounting stays in media frames.
            let media_frames = block.len() / 2;
            block = self.stretch.process(std::mem::take(&mut block));
            if block.is_empty() {
                continue;
            }
            let late = runs_out.map(|at| at.elapsed()).unwrap_or_default();
            if late > Duration::from_millis(30) {
                ytm_log::warn!("native: stage=underrun ms={}", late.as_millis());
            }
            if !self.write(sink, &block, media_frames, &mut failures)? {
                continue;
            }
            runs_out = sink
                .queued_seconds()
                .map(|queued| Instant::now() + Duration::from_secs_f64(queued.max(0.0)));
            // Metrics report what is heard.
            let volume = self.control.volume_gain();
            for sample in block.iter_mut() {
                *sample *= volume;
            }
            self.shared.metrics().record_pcm(&block);
            // Until the worker has made the new track current, its position
            // must not be shown against the old one.
            // Nor over the target of a seek still waiting.
            if self.control.acknowledged() < self.advances || self.control.seek_pending() {
                continue;
            }
            self.shared.metrics().set_position_ms(self.position_ms());
            let now = Instant::now();
            if published.is_none_or(|at| now.saturating_duration_since(at) >= PUBLISH_EVERY) {
                // Keep the shared state cache, UI and "Test this engine"
                // progress current while a track plays.
                self.shared.publish_state();
                published = Some(now);
            }
            // Sleep while the queue is full, never past the next publish. A
            // control wakes the thread at once; seeks still settling are
            // looked at block by block.
            if !self.control.seek_pending()
                && let Some(spare) = sink.spare_time()
            {
                let due = published.map_or(PUBLISH_EVERY, |at| {
                    (at + PUBLISH_EVERY).saturating_duration_since(Instant::now())
                });
                if !self.control.stopped() && !self.control.is_paused() {
                    std::thread::park_timeout(spare.min(due));
                }
            }
        }
    }

    /// Writes `block`, opening the output again after a device change. `false`:
    /// the new device runs at another rate and the block must be decoded again.
    fn write(
        &mut self,
        sink: &mut Box<dyn AudioSink>,
        block: &[f32],
        media_frames: usize,
        failures: &mut u32,
    ) -> Result<bool, NativeAudioError> {
        loop {
            let mut error = match sink.write(block) {
                Ok(()) => {
                    *failures = 0;
                    return Ok(true);
                }
                Err(error @ NativeAudioError::Output { .. }) => error,
                Err(error) => return Err(error),
            };
            let _ = sink.finish();
            loop {
                if *failures >= OUTPUT_TRIES {
                    return Err(error);
                }
                let due = Instant::now() + Duration::from_millis(25 << *failures);
                *failures += 1;
                // A pause holds the block here: a newly opened device
                // would sound it.
                while !self.control.stopped() && (Instant::now() < due || self.control.is_paused())
                {
                    if self.control.is_paused() {
                        // Each pause or sleep may lose the device again.
                        *failures = 0;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if self.control.stopped() {
                    return Err(NativeAudioError::Cancelled);
                }
                match create_sink_with_gain(&self.shared.output, self.control.gain()) {
                    Ok(opened) => {
                        *sink = opened;
                        break;
                    }
                    Err(refused @ NativeAudioError::Output { .. }) => error = refused,
                    Err(refused) => return Err(refused),
                }
            }
            let rate = sink.rate().max(1);
            if rate != self.rate {
                self.change_rate(rate, media_frames)?;
                return Ok(false);
            }
            // A seek made meanwhile replaces this block.
            if self.control.has_seek() {
                return Ok(false);
            }
        }
    }

    /// Where the current track is, as the listener counts it.
    fn position_ms(&self) -> u64 {
        match &self.join {
            Some(join) if join.switched => (join.used / 2) as u64 * 1000 / u64::from(self.rate),
            _ => self.base_ms + self.frames * 1000 / u64::from(self.rate),
        }
    }

    /// Takes a newly offered next track, and drops one that was withdrawn.
    /// `true`: `block` holds the ramp out of a withdrawn overlap.
    fn update_next(&mut self, block: &mut Vec<f32>) -> bool {
        let mode = self.shared.transition().mode;
        let mut slot = self.shared.next_slot();
        let withdrawn = self.next.as_ref().is_some_and(|(_, epoch)| *epoch != slot.epoch);
        if withdrawn && !self.join.as_ref().is_some_and(|join| join.switched) {
            drop(slot);
            self.abort_join(block);
            return !block.is_empty();
        }
        if self.next.is_none()
            && self.join.is_none()
            && mode != Mode::Off
            && let Some(mut item) = slot.item.take()
        {
            slot.taken = Some(item.stream.video_id.clone());
            let setting = self.shared.loudness();
            let rate = self.rate;
            item.normalizer.update(setting, rate);
            item.normalizer.snap_gain();
            self.next = Some((item, slot.epoch));
        }
        false
    }

    /// Drops the next track. If it was already sounding, `block` gets a short
    /// ramp from the curve back to the current track alone.
    fn abort_join(&mut self, block: &mut Vec<f32>) {
        block.clear();
        let join = self.join.take();
        let Some((next, _)) = self.next.take() else { return };
        next.stop.store(true, Ordering::Relaxed);
        let Some(join) = join.filter(|join| join.done > 0) else { return };
        let ramp = ((ABORT_SECONDS * self.rate as f32) as usize).min(self.main.buffer.len() / 2);
        let (from_out, from_in) = mix::gains(join.done, join.overlap, join.bend);
        let mut next = next;
        for index in 0..ramp {
            let t = (index + 1) as f32 / ramp as f32;
            let out = from_out + (1.0 - from_out) * t;
            let in_ = from_in * (1.0 - t);
            let at = join.used + index * 2;
            let left = self.main.buffer.pop_front().unwrap_or(0.0);
            let right = self.main.buffer.pop_front().unwrap_or(0.0);
            let (left, right) = self.main.normalizer.apply(left, right);
            let nl = next.head.get(at).copied().unwrap_or(0.0);
            let nr = next.head.get(at + 1).copied().unwrap_or(0.0);
            let (nl, nr) = next.normalizer.apply(nl, nr);
            let l = left * out + nl * in_;
            let r = right * out + nr * in_;
            block
                .extend([if l.is_finite() { l } else { 0.0 }, if r.is_finite() { r } else { 0.0 }]);
        }
        self.frames += ramp as u64;
    }

    /// Keeps the current track decoded ahead.
    fn fill(&mut self) -> Result<(), NativeAudioError> {
        let wanted = if self.shared.transition().mode == Mode::Off {
            1
        } else {
            (LOOKAHEAD_SECONDS * self.rate) as usize * 2
        };
        // Far enough to compare with a better stream opened ahead.
        let front = self.front();
        let wanted = self.candidate.as_ref().map_or(wanted, |(next, _)| {
            wanted.max((next.start.saturating_sub(front) as usize + MAX_LAG + WINDOW) * 2)
        });
        // A few packets per block, so the start is not delayed.
        for _ in 0..3 {
            if self.main.eof || self.main.buffer.len() >= wanted {
                break;
            }
            self.main.decode()?;
        }
        if self.main.eof
            && !self.main.cached_loudness
            && let Some(measurement) = self.main.normalizer.measurement()
        {
            self.shared.cache_loudness(&self.main.stream.video_id, measurement);
            self.main.cached_loudness = true;
        }
        Ok(())
    }

    /// Recomputes the boost target from the current setting and measurements,
    /// and publishes the status shown in Settings.
    fn refresh_loudness(&mut self) {
        let setting = self.shared.loudness();
        let rate = self.rate;
        self.main.normalizer.update(setting, rate);
        if let Some((next, _)) = self.next.as_mut() {
            next.normalizer.update(setting, rate);
        }
        // Past the midpoint of a join the screen shows the next track.
        let switched = self.join.as_ref().is_some_and(|join| join.switched);
        let (stream, normalizer) = match self.next.as_ref().filter(|_| switched) {
            Some((next, _)) => (&next.stream, &next.normalizer),
            None => (&self.main.stream, &self.main.normalizer),
        };
        let status = normalizer.status(setting, stream.is_live);
        // Once when a song starts and again whenever its gain moves.
        let gain = normalizer.gain_db();
        let same = self.logged.as_ref().filter(|(id, _)| *id == stream.video_id);
        if same.is_none_or(|(_, old)| *old != gain) {
            let reason = if same.is_some() { "setting changed" } else { "track start" };
            let basis = normalizer.basis();
            ytm_log::info!(
                "loudness: gain {gain:+.2} dB, reason={reason}, position={} ms, whole track {}",
                self.position_ms(),
                if basis.is_some() { "known" } else { "not known" }
            );
            self.logged = Some((stream.video_id.clone(), gain));
            *self.shared.held_gain.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((stream.video_id.clone(), basis));
        }
        self.shared.set_loudness_status(status);
    }

    /// Once the current track's end is known and the next one is here.
    fn plan(&mut self) {
        if self.join.is_some() || !self.main.eof {
            return;
        }
        let rate = self.rate;
        let setting = self.shared.transition();
        let Some((next, _)) = self.next.as_mut() else { return };
        let head_wanted = (setting.max_overlap_seconds().max(5) + 1) * rate;
        // Already there unless the output rate changed.
        if next.fill_head(rate, head_wanted as usize).is_err() {
            next.stop.store(true, Ordering::Relaxed);
            self.next = None;
            return;
        }
        let window = (rate / WINDOWS_PER_SECOND).max(1) as usize;
        let main_gain = self.main.normalizer.effective_gain();
        let next_gain = next.normalizer.effective_gain();
        let tail =
            transition::envelope(self.main.buffer.iter().map(|value| value * main_gain), window);
        let head = transition::envelope(next.head.iter().map(|value| value * next_gain), window);
        let next_frames = next
            .stream
            .duration_ms
            .map(|ms| ms.saturating_mul(u64::from(rate)) / 1000)
            .or_else(|| next.head_eof.then_some((next.head.len() / 2) as u64));
        let Plan { trim_tail, skip_head, overlap } = transition::plan(transition::Inputs {
            setting,
            same_album: next.same_album,
            rate,
            tail: &tail,
            tail_frames: self.main.buffer.len() / 2,
            head: &head,
            head_frames: next.head.len() / 2,
            next_frames,
            out_frames: self
                .main
                .stream
                .duration_ms
                .map(|ms| ms.saturating_mul(u64::from(rate)) / 1000),
        });
        self.main.buffer.truncate(self.main.buffer.len() - trim_tail * 2);
        let used = skip_head * 2;
        let tail = self.main.buffer.iter().skip(self.main.buffer.len() - overlap * 2).copied();
        let bend = mix::bend_gained(
            tail,
            main_gain,
            next.head.get(used..).unwrap_or(&[]),
            next_gain,
            0,
            overlap,
        );
        self.join = Some(Join { overlap, done: 0, used, switched: false, bend });
    }

    /// The frame of the song at the front of the current track's buffer.
    fn front(&self) -> u64 {
        self.base_ms * u64::from(self.rate) / 1000 + self.frames
    }

    /// Gives a waiting better stream up: the song stays as it is.
    fn drop_candidate(&mut self) {
        if let Some((next, _)) = self.candidate.take() {
            self.shared.set_preparing(&self.main.stream, false, &next.cancel);
        }
    }

    /// Takes a better stream that is ready, and starts the change to it once
    /// both signals are known to be at the same moment, or both are quiet.
    fn line_up(&mut self) {
        if self.swap.is_some() {
            return;
        }
        if let Some(offered) = self.shared.upgrade_slot().take() {
            self.candidate = Some((offered, 0));
        }
        let front = self.front();
        let busy = self.join.is_some() || self.next.is_some();
        let rate = self.rate;
        let Some((next, waited)) = self.candidate.as_mut() else { return };
        *waited += 1;
        let give_up = |why: &str| ytm_log::info!("premium upgrade: {why}");
        if next.cancel.load(Ordering::Relaxed) || busy || next.rate != rate {
            self.drop_candidate();
            return;
        }
        if *waited > UPGRADE_BLOCKS {
            give_up("no safe place to change");
            self.drop_candidate();
            return;
        }
        // Not there yet.
        if front < next.start + MAX_LAG as u64 {
            return;
        }
        // Keep no more of it than can still be used.
        let behind = (front - next.start) as usize - MAX_LAG;
        let gone = behind.min(next.buffer.len() / 2);
        next.buffer.drain(..gone * 2);
        next.start += gone as u64;
        let at = (front - next.start) as usize;
        let need = at + WINDOW + MAX_LAG;
        if !next.decode_to(need, 8) {
            give_up("the stream failed");
            self.drop_candidate();
            return;
        }
        if next.buffer.len() < need * 2 || self.main.buffer.len() < WINDOW * 2 {
            return;
        }
        let old = upgrade::mono(&self.main.buffer, 0, WINDOW);
        let quiet = upgrade::rms(&old[..FADE]) < QUIET
            && upgrade::rms(&upgrade::mono(&next.buffer, at, FADE)) < QUIET;
        let offset = if quiet {
            Some(at)
        } else if *waited % ALIGN_EVERY == 1 {
            let new = upgrade::mono(&next.buffer, at - MAX_LAG, WINDOW + 2 * MAX_LAG);
            upgrade::align(&old, &new).map(|found| at - MAX_LAG + found)
        } else {
            None
        };
        let Some(offset) = offset else { return };
        let Some((mut next, _)) = self.candidate.take() else { return };
        next.buffer.drain(..offset * 2);
        ytm_log::info!(
            "premium upgrade: playing after {} ms ({})",
            next.asked.elapsed().as_millis(),
            if quiet { "quiet spot" } else { "aligned" }
        );
        self.swap = Some(Swap { deck: Deck::from(next), done: 0 });
    }

    /// The next part of the fade from the current stream to the better one,
    /// both of the same signal: equal gain.
    fn fade_block(&mut self, block: &mut Vec<f32>) -> bool {
        let Some(swap) = self.swap.as_mut() else { return false };
        let count = BLOCK.min(FADE - swap.done).min(self.main.buffer.len() / 2);
        while swap.deck.buffer.len() < count * 2 && !swap.deck.eof {
            if swap.deck.decode().is_err() {
                // Finish on the old stream.
                self.swap = None;
                return false;
            }
        }
        let start = swap.done;
        for index in 0..count {
            let t = (start + index + 1) as f32 / FADE as f32;
            let gain = self.main.normalizer.next_gain();
            let old_l = self.main.buffer.pop_front().unwrap_or(0.0);
            let old_r = self.main.buffer.pop_front().unwrap_or(0.0);
            let new_l = swap.deck.buffer.pop_front().unwrap_or(old_l);
            let new_r = swap.deck.buffer.pop_front().unwrap_or(old_r);
            let left = (old_l * (1.0 - t) + new_l * t) * gain;
            let right = (old_r * (1.0 - t) + new_r * t) * gain;
            block.push(if left.is_finite() { left } else { 0.0 });
            block.push(if right.is_finite() { right } else { 0.0 });
        }
        swap.done += count;
        self.frames += count as u64;
        if swap.done >= FADE || self.main.buffer.is_empty() {
            self.finish_swap();
        }
        !block.is_empty()
    }

    /// The better stream is the only one; the old one is dropped.
    fn finish_swap(&mut self) {
        let Some(swap) = self.swap.take() else { return };
        let mut deck = swap.deck;
        // The better stream is the same recording: keep the track's measurement
        // and gain instead of starting over from an offset.
        deck.normalizer =
            std::mem::replace(&mut self.main.normalizer, TrackNormalizer::new(self.rate));
        deck.cached_loudness = false;
        // The meter goes on where the new stream is; repeats are skipped.
        deck.normalizer.seek_to(self.front());
        deck.normalizer.feed(deck.buffer.make_contiguous());
        self.main = deck;
        (self.upgraded)(self.main.stream.clone());
    }

    /// Puts the next audio into `block`; `false` when there is none right now.
    fn next_block(&mut self, block: &mut Vec<f32>) -> bool {
        block.clear();
        if self.swap.is_some() && self.join.is_none() && self.fade_block(block) {
            return true;
        }
        let have = self.main.buffer.len() / 2;
        let Some(join) = self.join.as_ref() else {
            self.take_main(block, have.min(BLOCK));
            return !block.is_empty();
        };
        let (overlap, done, used, bend) = (join.overlap, join.done, join.used, join.bend);
        let before = have.saturating_sub(overlap - done);
        if before > 0 {
            self.take_main(block, before.min(BLOCK));
            return true;
        }
        let count = have.min(BLOCK);
        if count == 0 {
            self.switch();
            self.promote();
            return false;
        }
        let setting = self.shared.loudness();
        let rate = self.rate;
        let Some((next, _)) = self.next.as_mut() else { return false };
        let wanted = used / 2 + count;
        if next.head.len() < wanted * 2 && !next.head_eof {
            self.control.also_stop(Arc::clone(&next.stop));
            if next.fill_head(rate, wanted).is_err() {
                // The next track failed: finish this one alone.
                self.abort_join(block);
                return !block.is_empty();
            }
            next.normalizer.update(setting, rate);
            if next.head_eof
                && !next.cached_loudness
                && let Some(measurement) = next.normalizer.measurement()
            {
                self.shared.cache_loudness(&next.stream.video_id, measurement);
                next.cached_loudness = true;
            }
        }
        let (mut left, mut right) = (Vec::new(), Vec::new());
        // Drain the outgoing frames and scale them by the outgoing track's gain.
        while left.len() < count {
            let l = self.main.buffer.pop_front().unwrap_or(0.0);
            let r = self.main.buffer.pop_front().unwrap_or(0.0);
            let (l, r) = self.main.normalizer.apply(l, r);
            left.push(l);
            right.push(r);
        }
        for (l, r) in left.iter().zip(right.iter()) {
            block.push(*l);
            block.push(*r);
        }
        // Scale only the incoming frames this block consumes.
        self.scratch.clear();
        let start = used.min(next.head.len());
        let incoming = next.head.get(start..).unwrap_or(&[]);
        let frames = count.min(incoming.len() / 2);
        for index in 0..frames {
            let (l, r) = next.normalizer.apply(incoming[index * 2], incoming[index * 2 + 1]);
            self.scratch.push(l);
            self.scratch.push(r);
        }
        mix::crossfade(block, &self.scratch, done, overlap, bend);
        self.frames += count as u64;
        if let Some(join) = self.join.as_mut() {
            join.used += count * 2;
            join.done += count;
            let (done, overlap) = (join.done, join.overlap);
            if done * 2 >= overlap {
                self.switch();
            }
            if done >= overlap {
                self.promote();
            }
        }
        true
    }

    /// `count` frames of the current track alone, with its boost gain.
    fn take_main(&mut self, block: &mut Vec<f32>, count: usize) {
        for _ in 0..count {
            let l = self.main.buffer.pop_front().unwrap_or(0.0);
            let r = self.main.buffer.pop_front().unwrap_or(0.0);
            let (left, right) = self.main.normalizer.apply(l, r);
            block.push(left);
            block.push(right);
        }
        self.frames += count as u64;
    }

    /// Tells the worker, once, that the next track is now the current one.
    fn switch(&mut self) {
        let Some(join) = self.join.as_mut() else { return };
        let Some((next, _)) = self.next.as_ref() else { return };
        if join.switched {
            return;
        }
        join.switched = true;
        self.advances += 1;
        let position_ms = (join.used / 2) as u64 * 1000 / u64::from(self.rate);
        (self.advance)(Advance { stream: next.stream.clone(), position_ms, number: self.advances });
    }

    /// The next track becomes the only one.
    fn promote(&mut self) {
        let Some(join) = self.join.take() else { return };
        let Some((next, _)) = self.next.take() else { return };
        self.control.also_stop(next.stop);
        self.base_ms = 0;
        self.frames = (join.used / 2) as u64;
        let mut buffer = VecDeque::from(next.head);
        buffer.drain(..join.used.min(buffer.len()));
        self.main = Deck {
            decoder: next.decoder,
            stream: next.stream,
            buffer,
            eof: next.head_eof,
            normalizer: next.normalizer,
            cached_loudness: next.cached_loudness,
        };
    }

    fn seek(&mut self, ms: u64) -> Result<(), NativeAudioError> {
        if self.main.stream.is_live {
            return Ok(());
        }
        // Past the midpoint the seek belongs to the new track; before it, the
        // join is planned again.
        if self.join.as_ref().is_some_and(|join| join.switched) {
            self.promote();
        }
        self.join = None;
        // A seek breaks the sound anyway: go on with the better stream.
        self.finish_swap();
        let mut moved = false;
        let usable = self.candidate.as_mut().is_some_and(|(next, _)| {
            !next.cancel.load(Ordering::Relaxed)
                && next.rate == self.rate
                && next.decoder.seek(ms as f64 / 1000.0).is_ok()
        });
        if usable && let Some((mut next, _)) = self.candidate.take() {
            next.buffer.clear();
            next.eof = false;
            let mut deck = Deck::from(next);
            deck.normalizer =
                std::mem::replace(&mut self.main.normalizer, TrackNormalizer::new(self.rate));
            deck.cached_loudness = false;
            self.main = deck;
            (self.upgraded)(self.main.stream.clone());
            moved = true;
        }
        if !moved {
            self.drop_candidate();
            self.main.decoder.seek(ms as f64 / 1000.0)?;
        }
        self.main.buffer.clear();
        self.main.eof = false;
        self.main.normalizer.seek_to(ms * u64::from(self.rate) / 1000);
        self.base_ms = ms;
        self.frames = 0;
        let speed = self.shared.speed();
        self.speed = speed;
        self.stretch.reset(self.rate, speed);
        Ok(())
    }

    /// The new output device runs at another rate: decode again from here.
    fn change_rate(&mut self, rate: u32, unwritten_media: usize) -> Result<(), NativeAudioError> {
        // The block that could not be written is already counted; it held
        // `unwritten_media` media frames, whatever the output speed.
        let unwritten_ms = unwritten_media as u64 * 1000 / u64::from(self.rate);
        let position = self.position_ms().saturating_sub(unwritten_ms);
        let old_rate = self.rate;
        // An overlap already sounding goes on from where it was heard.
        let sounding = self.join.as_ref().filter(|join| !join.switched && join.done > 0).map(|j| {
            let done = j.done.saturating_sub(unwritten_media);
            (done, j.overlap - done, (j.used / 2).saturating_sub(unwritten_media))
        });
        // A waiting stream is at the old rate; one already fading in stays.
        self.drop_candidate();
        self.finish_swap();
        self.rate = rate;
        self.shared.set_output_rate(rate);
        if self.join.as_ref().is_some_and(|join| join.switched) {
            self.promote();
        }
        self.main.normalizer.reset_rate(rate);
        self.main.decoder.set_output_rate(rate);
        if self.main.stream.is_live {
            // A live stream cannot be rewound to the heard position; continue
            // from the next decoded packet and keep the clock in step.
            self.main.buffer.clear();
            self.main.eof = false;
            self.base_ms = position;
            self.frames = 0;
            return Ok(());
        }
        self.seek(position)?;
        if let Some((done, left, used)) = sounding {
            let scale =
                |frames: usize| (frames as u64 * u64::from(rate) / u64::from(old_rate)) as usize;
            self.rejoin(scale(done), scale(left), scale(used))?;
        }
        Ok(())
    }

    /// Takes up a crossfade again after both tracks must be decoded anew:
    /// `done` and `left` frames of it, `used` frames into the next track.
    fn rejoin(&mut self, done: usize, left: usize, used: usize) -> Result<(), NativeAudioError> {
        while !self.main.eof {
            self.main.decode()?;
        }
        self.main.buffer.truncate(left * 2);
        let left = self.main.buffer.len() / 2;
        let Some((next, _)) = self.next.as_mut() else { return Ok(()) };
        self.control.also_stop(Arc::clone(&next.stop));
        if next.fill_head(self.rate, used + left).is_err() {
            // The next track failed: finish this one alone.
            next.stop.store(true, Ordering::Relaxed);
            self.next = None;
            return Ok(());
        }
        let (overlap, used) = (done + left, used * 2);
        let tail = self.main.buffer.iter().copied();
        let main_gain = self.main.normalizer.effective_gain();
        let next_gain = next.normalizer.effective_gain();
        let bend = mix::bend_gained(
            tail,
            main_gain,
            next.head.get(used..).unwrap_or(&[]),
            next_gain,
            done,
            overlap,
        );
        self.join = Some(Join { overlap, done, used, switched: false, bend });
        Ok(())
    }

    /// Leaves an unused next track for the worker.
    fn give_back(&mut self) {
        let switched = self.join.as_ref().is_some_and(|join| join.switched);
        let Some((next, epoch)) = self.next.take() else { return };
        let mut slot = self.shared.next_slot();
        if slot.epoch != epoch {
            return;
        }
        slot.taken = None;
        if !switched && !next.stop.load(Ordering::Relaxed) {
            slot.item = Some(next);
        }
    }
}
