//! Lightweight playback metrics shared between the playback thread, the engine
//! and the test binary. All fields are atomics so `state()` and measurements
//! never block on the audio pipeline.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

/// Metrics for the current playback session.
pub struct PlaybackMetrics {
    play_started: Mutex<Option<Instant>>,
    first_sound_ms: AtomicU64,
    pcm_frames: AtomicU64,
    non_silent_frames: AtomicU64,
    peak_bits: AtomicU32,
    position_ms: AtomicU64,
    ended: AtomicBool,
    /// Ms from the click until the address, and then the decoder, were ready.
    resolved_ms: AtomicU64,
    ready_ms: AtomicU64,
}

impl Default for PlaybackMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackMetrics {
    /// Empty metrics (no sound seen yet).
    pub fn new() -> Self {
        Self {
            play_started: Mutex::new(None),
            first_sound_ms: AtomicU64::new(u64::MAX),
            pcm_frames: AtomicU64::new(0),
            non_silent_frames: AtomicU64::new(0),
            peak_bits: AtomicU32::new(0),
            position_ms: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            resolved_ms: AtomicU64::new(0),
            ready_ms: AtomicU64::new(0),
        }
    }

    /// Resets counters and marks the start instant of a new playback session.
    pub fn reset(&self) {
        *self.play_started.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        self.first_sound_ms.store(u64::MAX, Ordering::Relaxed);
        self.pcm_frames.store(0, Ordering::Relaxed);
        self.non_silent_frames.store(0, Ordering::Relaxed);
        self.peak_bits.store(0, Ordering::Relaxed);
        self.position_ms.store(0, Ordering::Relaxed);
        self.ended.store(false, Ordering::Relaxed);
        self.resolved_ms.store(0, Ordering::Relaxed);
        self.ready_ms.store(0, Ordering::Relaxed);
    }

    fn since_click(&self) -> u64 {
        self.play_started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map_or(0, |start| start.elapsed().as_millis() as u64)
    }

    /// The media address of the clicked track is in hand.
    pub fn mark_resolved(&self) {
        self.resolved_ms.store(self.since_click(), Ordering::Relaxed);
    }

    /// The clicked track's decoder has its first bytes and is open.
    pub fn mark_ready(&self) {
        self.ready_ms.store(self.since_click(), Ordering::Relaxed);
    }

    /// Records a block of stereo 48 kHz samples produced by the decoder.
    pub fn record_pcm(&self, samples: &[f32]) {
        let frames = (samples.len() / 2) as u64;
        self.pcm_frames.fetch_add(frames, Ordering::Relaxed);
        let mut peak = f32::from_bits(self.peak_bits.load(Ordering::Relaxed));
        let mut non_silent = 0u64;
        for &sample in samples {
            let abs = sample.abs();
            if abs > peak {
                peak = abs;
            }
            if abs > 1e-4 {
                non_silent += 1;
            }
        }
        if peak.is_finite() {
            let mut current = self.peak_bits.load(Ordering::Relaxed);
            loop {
                if f32::from_bits(current) >= peak {
                    break;
                }
                match self.peak_bits.compare_exchange_weak(
                    current,
                    peak.to_bits(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(next) => current = next,
                }
            }
        }
        if non_silent > 0 {
            self.non_silent_frames.fetch_add(frames, Ordering::Relaxed);
            if self.first_sound_ms.load(Ordering::Relaxed) == u64::MAX {
                let elapsed = self
                    .play_started
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .map(|start| start.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                let first = self.first_sound_ms.compare_exchange(
                    u64::MAX,
                    elapsed,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                if first.is_ok() {
                    let resolved = self.resolved_ms.load(Ordering::Relaxed);
                    let ready = self.ready_ms.load(Ordering::Relaxed);
                    let clicked = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |now| (now.as_millis() as u64).saturating_sub(elapsed));
                    ytm_log::info!(
                        "playback: start-times click_unix_ms={clicked} address_ms={resolved} \
                         open_ms={} sound_ms={} total_ms={elapsed}",
                        ready.saturating_sub(resolved),
                        elapsed.saturating_sub(ready.max(resolved)),
                    );
                }
            }
        }
    }

    /// Updates the playback position in milliseconds.
    pub fn set_position_ms(&self, position_ms: u64) {
        self.position_ms.store(position_ms, Ordering::Relaxed);
    }

    /// Current position in milliseconds.
    pub fn position_ms(&self) -> u64 {
        self.position_ms.load(Ordering::Relaxed)
    }

    /// Marks the track as ended.
    pub fn set_ended(&self, ended: bool) {
        self.ended.store(ended, Ordering::Relaxed);
    }

    /// Whether the track ended naturally.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// Snapshot for diagnostics and measurement output.
    pub fn snapshot(&self) -> MetricsSnapshot {
        let first_sound_ms = self.first_sound_ms.load(Ordering::Relaxed);
        MetricsSnapshot {
            first_sound_ms: if first_sound_ms == u64::MAX { None } else { Some(first_sound_ms) },
            pcm_frames: self.pcm_frames.load(Ordering::Relaxed),
            non_silent_frames: self.non_silent_frames.load(Ordering::Relaxed),
            peak: f32::from_bits(self.peak_bits.load(Ordering::Relaxed)),
            position_ms: self.position_ms.load(Ordering::Relaxed),
            ended: self.ended.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of [`PlaybackMetrics`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MetricsSnapshot {
    /// Time from play start to the first non-silent decoded frame (ms).
    pub first_sound_ms: Option<u64>,
    /// Total stereo frames decoded/written.
    pub pcm_frames: u64,
    /// Frames containing at least one non-silent sample.
    pub non_silent_frames: u64,
    /// Peak absolute sample value (0.0..=1.0 nominal).
    pub peak: f32,
    /// Current position in milliseconds.
    pub position_ms: u64,
    /// Whether the track ended.
    pub ended: bool,
}
