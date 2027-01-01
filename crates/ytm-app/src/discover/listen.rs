//! One listening session: what was really heard of one song, and how it ended.

use ytm_core::{PlayerState, RepeatMode, VideoState};
use ytm_recommend::{Feedback, ListenEnd, SongRef};

/// Largest progress step that is listening rather than a seek.
const MAX_STEP_SECS: f64 = 3.0;
/// The longest a natural change comes before the end (crossfade).
const END_WINDOW_SECS: f64 = 15.0;
/// This close to the end and not playing: the song ran out.
const RAN_OUT_SECS: f64 = 2.0;

/// A change of song the user asked for, noted before the player acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// The user skipped to the next song.
    Next,
    /// The user went back to the previous song.
    Previous,
    /// Another song or list.
    Other,
}

pub(super) struct Session {
    pub video_id: String,
    pub song: Option<SongRef>,
    /// Disregarded while playing: that decision is all that is recorded.
    pub silent: bool,
    /// Playback reported an error; nothing may be read into how this ends.
    pub failed: bool,
    chosen: bool,
    position: f64,
    duration: f64,
    heard: f64,
    /// Heard since the song last started over.
    pass: f64,
    repeats: u16,
    playing: bool,
    played: bool,
}

impl Session {
    pub fn new(video_id: &str, chosen: bool) -> Self {
        Self {
            video_id: video_id.to_owned(),
            song: None,
            silent: false,
            failed: false,
            chosen,
            position: 0.0,
            duration: 0.0,
            heard: 0.0,
            pass: 0.0,
            repeats: 0,
            playing: false,
            played: false,
        }
    }

    /// Whether `state` jumped back to the start of this song.
    pub fn back_at_start(&self, state: &PlayerState) -> bool {
        let position = state.video_progress;
        position < self.position - MAX_STEP_SECS && position <= END_WINDOW_SECS
    }

    /// Takes one player sample of this song.
    pub fn observe(&mut self, state: &PlayerState) {
        let position =
            if state.video_progress.is_finite() { state.video_progress.max(0.0) } else { 0.0 };
        let duration = state.track.as_ref().map_or(0, |track| track.duration_seconds);
        if duration > 0 {
            self.duration = f64::from(duration);
        }
        let playing = state.track_state == VideoState::Playing && !state.ad_playing;
        let step = position - self.position;
        let looping = state.queue.as_ref().is_some_and(|q| q.repeat_mode == RepeatMode::One);
        // Starting over after most of it was heard, or a repeat-one loop. A
        // small seek back is neither.
        if self.back_at_start(state)
            && self.duration > 0.0
            && (self.pass >= self.duration * 0.5 || (looping && self.near_end()))
        {
            self.repeats = self.repeats.saturating_add(1);
            self.pass = 0.0;
        } else if playing && step > 0.0 && step <= MAX_STEP_SECS {
            self.heard += step;
            self.pass += step;
            self.failed = false;
        }
        self.position = position;
        self.playing = playing;
        self.played |= playing;
    }

    /// Close enough to the end for a change to be the natural one.
    fn near_end(&self) -> bool {
        self.duration > 0.0
            && self.position >= self.duration - END_WINDOW_SECS.min(self.duration / 4.0)
    }

    fn ran_out(&self) -> bool {
        !self.playing && self.duration > 0.0 && self.position >= self.duration - RAN_OUT_SECS
    }

    /// The end when the song changed. When unsure it is `Stopped`.
    pub fn changed_end(&self, intent: Option<Intent>) -> ListenEnd {
        match intent {
            _ if self.failed => ListenEnd::Stopped,
            _ if self.ran_out() => ListenEnd::Finished,
            Some(Intent::Next | Intent::Previous) => ListenEnd::Skipped,
            Some(Intent::Other) => ListenEnd::Replaced,
            None if self.near_end() => ListenEnd::Finished,
            None => ListenEnd::Stopped,
        }
    }

    /// The end when the app, the account or a stop cuts the song off.
    pub fn cut_end(&self) -> ListenEnd {
        if !self.failed && self.ran_out() { ListenEnd::Finished } else { ListenEnd::Stopped }
    }

    /// What to tell the engine; nothing for a song that never sounded.
    pub fn feedback(&self, end: ListenEnd) -> Option<Feedback> {
        if self.silent || !self.played || self.duration <= 0.0 {
            return None;
        }
        Some(Feedback::Listened {
            heard_secs: self.heard as f32,
            duration_secs: self.duration as f32,
            position: (self.position / self.duration).clamp(0.0, 1.0) as f32,
            repeats: self.repeats,
            chosen: self.chosen,
            end,
        })
    }
}
