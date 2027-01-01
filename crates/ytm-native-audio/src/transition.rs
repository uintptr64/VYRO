//! The decision "how do these two tracks join". Pure: envelopes and lengths in,
//! trim points and overlap out.

/// What the user chose (`playback.transition` and `playback.crossfadeSeconds`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// The next track starts on a new output stream, as if chosen by hand.
    #[default]
    Off,
    /// Sample-exact continuation.
    Gapless,
    /// Gapless inside an album, otherwise a fade shaped by the audio.
    Smart,
    /// A fixed crossfade; still gapless inside an album.
    Crossfade,
}

/// The mode and its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionSetting {
    /// The kind of join.
    pub mode: Mode,
    /// Crossfade length, and the upper limit for `Smart` (1..=12).
    pub seconds: u8,
}

impl Default for TransitionSetting {
    fn default() -> Self {
        Self { mode: Mode::Off, seconds: 6 }
    }
}

impl TransitionSetting {
    /// From the stored setting; an unknown name means `smart`.
    pub fn from_setting(name: &str, seconds: i64) -> Self {
        let mode = match name {
            "off" => Mode::Off,
            "gapless" => Mode::Gapless,
            "crossfade" => Mode::Crossfade,
            _ => Mode::Smart,
        };
        Self { mode, seconds: seconds.clamp(1, 12) as u8 }
    }

    /// Longest overlap this setting can ask for, in seconds.
    pub fn max_overlap_seconds(self) -> u32 {
        match self.mode {
            Mode::Off | Mode::Gapless => 0,
            Mode::Smart | Mode::Crossfade => u32::from(self.seconds),
        }
    }
}

/// Loudness windows per second.
pub const WINDOWS_PER_SECOND: u32 = 20;
/// Longest tail looked at.
pub const TAIL_SECONDS: u32 = 12;

/// Level under which a window counts as silence (-60 dBFS).
const SILENCE: f32 = 0.001;
/// Overlap for a track that ends hard and loud.
const HARD_END_SECONDS: f32 = 1.5;

/// Short-term RMS of interleaved stereo, one value per window of `window`
/// frames; a last partial window counts.
pub fn envelope(samples: impl Iterator<Item = f32>, window: usize) -> Vec<f32> {
    let size = window.max(1) * 2;
    let mut out = Vec::new();
    let (mut sum, mut count) = (0.0f32, 0usize);
    for sample in samples {
        sum += sample * sample;
        count += 1;
        if count == size {
            out.push((sum / count as f32).sqrt());
            (sum, count) = (0.0, 0);
        }
    }
    if count > 0 {
        out.push((sum / count as f32).sqrt());
    }
    out
}

/// Everything the decision looks at. Lengths are stereo frames.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    /// The user's choice.
    pub setting: TransitionSetting,
    /// The next track follows this one on the same album.
    pub same_album: bool,
    /// Frames per second of both tracks (the output rate).
    pub rate: u32,
    /// Envelope of the outgoing tail, ending at the track's last frame.
    pub tail: &'a [f32],
    /// Frames of the outgoing track not yet played.
    pub tail_frames: usize,
    /// Envelope of the incoming head, from its first frame.
    pub head: &'a [f32],
    /// Frames of the incoming head that were decoded.
    pub head_frames: usize,
    /// Whole length of the incoming track, when known.
    pub next_frames: Option<u64>,
    /// Whole length of the outgoing track, when known.
    pub out_frames: Option<u64>,
}

/// How the tracks join. All zero is plain gapless.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Plan {
    /// Silent frames dropped from the end of the outgoing track.
    pub trim_tail: usize,
    /// Silent frames dropped from the start of the incoming track.
    pub skip_head: usize,
    /// Frames in which both play, with equal-power gains.
    pub overlap: usize,
}

/// Decides the join. Never cuts more than silence; the overlap is at most half
/// of either track.
pub fn plan(inputs: Inputs<'_>) -> Plan {
    let Inputs { setting, same_album, rate, tail, tail_frames, head, head_frames, .. } = inputs;
    if same_album || matches!(setting.mode, Mode::Off | Mode::Gapless) {
        return Plan::default();
    }
    let window = (rate / WINDOWS_PER_SECOND).max(1) as usize;

    // Silence at the end of the outgoing track. The last window may be partial.
    let quiet_tail = tail.iter().rev().take_while(|&&level| level < SILENCE).count();
    let audible_windows = tail.len() - quiet_tail;
    let trim_tail = if quiet_tail == 0 {
        0
    } else {
        let partial = match tail_frames % window {
            0 => window,
            rest => rest,
        };
        (partial + (quiet_tail - 1) * window).min(tail_frames)
    };
    let quiet_head = head.iter().take_while(|&&level| level < SILENCE).count();
    let skip_head = (quiet_head * window).min(head_frames);

    let audible_out = tail_frames - trim_tail;
    let audible_in = head_frames - skip_head;
    let wanted_seconds = match setting.mode {
        Mode::Crossfade => f32::from(setting.seconds),
        _ => {
            let fade = fade_out_seconds(&tail[..audible_windows]);
            let max = f32::from(setting.seconds);
            if fade >= 1.0 { fade.min(max) } else { HARD_END_SECONDS.min(max) }
        }
    };
    let mut overlap = (wanted_seconds * rate as f32) as usize;
    overlap = overlap.min(audible_out).min(audible_in);
    if let Some(total) = inputs.next_frames {
        overlap = overlap.min(usize::try_from(total / 2).unwrap_or(usize::MAX));
    }
    if let Some(total) = inputs.out_frames {
        overlap = overlap.min(usize::try_from(total / 2).unwrap_or(usize::MAX));
    }
    // Too short to be heard as a fade: join directly.
    if overlap < window {
        overlap = 0;
    }
    Plan { trim_tail, skip_head, overlap }
}

/// Length of the track's own fade-out: the time since it was last near its
/// usual level.
fn fade_out_seconds(levels: &[f32]) -> f32 {
    if levels.is_empty() {
        return 0.0;
    }
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    let usual = sorted[sorted.len() * 9 / 10];
    let last_loud = levels.iter().rposition(|&level| level >= usual * 0.5).unwrap_or(0);
    (levels.len() - 1 - last_loud) as f32 / WINDOWS_PER_SECOND as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const W: usize = 2_400;

    fn levels(parts: &[(f32, f32)]) -> Vec<f32> {
        parts
            .iter()
            .flat_map(|&(seconds, level)| {
                std::iter::repeat_n(level, (seconds * WINDOWS_PER_SECOND as f32) as usize)
            })
            .collect()
    }

    fn run(mode: Mode, seconds: u8, tail: &[f32], head: &[f32]) -> Plan {
        plan(Inputs {
            setting: TransitionSetting { mode, seconds },
            same_album: false,
            rate: RATE,
            tail,
            tail_frames: tail.len() * W,
            head,
            head_frames: head.len() * W,
            next_frames: None,
            out_frames: Some((tail.len() * W) as u64),
        })
    }

    #[test]
    fn gapless_and_albums_never_cut_anything() {
        let tail = levels(&[(10.0, 0.3), (2.0, 0.0)]);
        let head = levels(&[(1.0, 0.0), (5.0, 0.3)]);
        assert_eq!(run(Mode::Gapless, 6, &tail, &head), Plan::default());
        let inside_album = plan(Inputs {
            setting: TransitionSetting { mode: Mode::Crossfade, seconds: 6 },
            same_album: true,
            rate: RATE,
            tail: &tail,
            tail_frames: tail.len() * W,
            head: &head,
            head_frames: head.len() * W,
            next_frames: None,
            out_frames: None,
        });
        assert_eq!(inside_album, Plan::default());
    }

    #[test]
    fn smart_skips_silence_and_follows_the_fade_out() {
        // 7 s loud, 4 s falling, 1 s silent; next starts after 0.5 s.
        let mut tail = levels(&[(7.0, 0.3)]);
        tail.extend((0..80).map(|i| 0.14 * (1.0 - i as f32 / 80.0) + 0.002));
        tail.extend(levels(&[(1.0, 0.0)]));
        let head = levels(&[(0.5, 0.0), (6.0, 0.3)]);
        let plan = run(Mode::Smart, 6, &tail, &head);
        assert_eq!(plan.trim_tail, RATE as usize);
        assert_eq!(plan.skip_head, RATE as usize / 2);
        let overlap = plan.overlap as f32 / RATE as f32;
        assert!((3.8..=4.1).contains(&overlap), "{overlap}");
        // The setting is the upper limit.
        assert_eq!(run(Mode::Smart, 2, &tail, &head).overlap, 2 * RATE as usize);
    }

    #[test]
    fn a_hard_loud_ending_gets_a_short_fade_and_crossfade_is_fixed() {
        let tail = levels(&[(12.0, 0.4)]);
        let head = levels(&[(8.0, 0.4)]);
        assert_eq!(run(Mode::Smart, 12, &tail, &head).overlap, 72_000);
        assert_eq!(run(Mode::Crossfade, 6, &tail, &head).overlap, 6 * RATE as usize);
        assert_eq!(run(Mode::Smart, 1, &tail, &head).overlap, RATE as usize);
    }

    #[test]
    fn very_short_and_silent_tracks_stay_bounded() {
        let short = levels(&[(1.0, 0.3)]);
        let long = levels(&[(10.0, 0.3)]);
        assert_eq!(run(Mode::Crossfade, 12, &short, &long).overlap, RATE as usize / 2);
        assert!(run(Mode::Crossfade, 12, &long, &short).overlap <= RATE as usize);
        let tiny = levels(&[(0.05, 0.3)]);
        assert_eq!(run(Mode::Crossfade, 12, &tiny, &long).overlap, 0);
        let silent = levels(&[(3.0, 0.0)]);
        let plan = run(Mode::Smart, 6, &silent, &silent);
        assert_eq!((plan.overlap, plan.trim_tail), (0, silent.len() * W));
        // Nothing decoded yet, unknown lengths.
        assert_eq!(run(Mode::Crossfade, 6, &[], &[]), Plan::default());
    }

    #[test]
    fn the_envelope_is_rms_per_window_with_a_partial_last_one() {
        let samples = [vec![0.5f32; 200], vec![0.0; 100]].concat();
        let levels = envelope(samples.into_iter(), 100);
        assert_eq!(levels, vec![0.5, 0.0]);
    }

    #[test]
    fn stored_values_are_read_safely() {
        assert_eq!(TransitionSetting::from_setting("off", 99).mode, Mode::Off);
        assert_eq!(TransitionSetting::from_setting("what", 0).seconds, 1);
        assert_eq!(TransitionSetting::from_setting("what", 99).seconds, 12);
    }
}
