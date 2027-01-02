//! Playback that has stopped advancing (a slow or lost connection) is not "playing".

use std::time::{Duration, Instant};

use ytm_core::{Command, PlayerState, VideoState};

/// How long a position that was advancing must stand still before it counts.
pub(crate) const STALL_AFTER: Duration = Duration::from_millis(2_500);
/// The same before any audio of a new song or seek has played: opening the stream
/// takes longer than a gap in a running one.
pub(crate) const START_STALL_AFTER: Duration = Duration::from_secs(6);
/// How often the position is looked at.
pub(crate) const LOOK_EVERY: Duration = Duration::from_millis(500);

/// More than playback covers between two looks, at any speed.
const LONGEST_STEP_MS: u64 = 2_000;

/// Whether a command moves or holds the song, which starts the wait over. Volume,
/// likes and the queue leave a stall as it is.
pub(crate) fn restarts_the_wait(command: &Command) -> bool {
    matches!(
        command,
        Command::PlayPause
            | Command::Play
            | Command::Pause
            | Command::Next
            | Command::Previous
            | Command::SeekTo(_)
            | Command::PlayQueueIndex(_)
            | Command::Navigate(_)
    )
}

/// Follows the position of the song while it is meant to play.
pub(crate) struct StallWatch {
    position: u64,
    commands: u64,
    /// Whether audio has advanced since the song started or was last moved.
    moved: bool,
    since: Instant,
}

impl StallWatch {
    pub(crate) fn new(now: Instant) -> Self {
        Self { position: 0, commands: 0, moved: false, since: now }
    }

    /// Whether playback stands still. `commands` counts the commands taken, so that
    /// a pause and play in between two looks starts the wait over.
    pub(crate) fn look(
        &mut self,
        playing: bool,
        position: u64,
        commands: u64,
        now: Instant,
    ) -> bool {
        if !playing || position != self.position || commands != self.commands {
            // A step back or a long step forward is a seek or another song.
            let advanced = position.checked_sub(self.position);
            self.moved = playing
                && commands == self.commands
                && advanced.is_some_and(|step| step <= LONGEST_STEP_MS);
            (self.position, self.commands, self.since) = (position, commands, now);
            return false;
        }
        let after = if self.moved { STALL_AFTER } else { START_STALL_AFTER };
        now.duration_since(self.since) >= after
    }
}

/// What the rest of the app is told: a stalled song is waiting, not playing.
pub(crate) fn present(state: &mut PlayerState, stalled: bool) {
    if stalled && state.track_state == VideoState::Playing {
        state.track_state = VideoState::Buffering;
        state.stalled = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watch fed the way the engine feeds it, every half second.
    fn looks(watch: &mut StallWatch, start: Instant, from: u64, to: u64, position: u64) -> bool {
        (from..=to)
            .step_by(500)
            .any(|ms| watch.look(true, position, 0, start + Duration::from_millis(ms)))
    }

    #[test]
    fn a_song_that_was_advancing_stalls_after_a_short_wait() {
        let start = Instant::now();
        let mut watch = StallWatch::new(start);
        assert!(!looks(&mut watch, start, 0, 0, 0));
        assert!(!looks(&mut watch, start, 500, 500, 400));
        assert!(!looks(&mut watch, start, 1_000, 2_500, 400));
        assert!(looks(&mut watch, start, 3_000, 3_000, 400));
        assert!(!looks(&mut watch, start, 4_000, 4_000, 900), "data again");
    }

    #[test]
    fn a_slow_start_seek_or_song_change_is_not_a_stall() {
        let start = Instant::now();
        let mut watch = StallWatch::new(start);
        assert!(!looks(&mut watch, start, 0, 5_500, 0), "a song opening");
        assert!(!looks(&mut watch, start, 6_000, 6_000, 500));
        assert!(!looks(&mut watch, start, 6_500, 12_000, 90_000), "a seek forward");
        assert!(!looks(&mut watch, start, 12_500, 12_500, 90_500));
        assert!(!looks(&mut watch, start, 13_000, 18_500, 0), "the next song");
        assert!(looks(&mut watch, start, 19_000, 19_500, 0), "one that never starts");
    }

    #[test]
    fn a_paused_song_never_stalls_and_play_starts_the_wait_over() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut watch = StallWatch::new(start);
        for ms in (0..60_000).step_by(500) {
            assert!(!watch.look(false, 100, 0, at(ms)));
        }
        assert!(!watch.look(true, 100, 1, at(60_000)));
        assert!(!watch.look(true, 100, 1, at(65_500)));
        assert!(watch.look(true, 100, 1, at(66_000)));
    }

    #[test]
    fn only_transport_commands_start_the_wait_over() {
        for command in [Command::PlayPause, Command::SeekTo(1.0), Command::Next] {
            assert!(restarts_the_wait(&command), "{command:?}");
        }
        for command in [Command::SetVolume(5), Command::Shuffle, Command::ToggleLike] {
            assert!(!restarts_the_wait(&command), "{command:?}");
        }
    }

    #[test]
    fn a_stalled_song_is_reported_as_waiting_and_a_paused_one_as_paused() {
        let playing = PlayerState { track_state: VideoState::Playing, ..PlayerState::default() };
        let mut state = playing.clone();
        present(&mut state, true);
        assert_eq!((state.track_state, state.stalled), (VideoState::Buffering, true));
        assert_eq!(state.track_state.media_playback_status(), "paused");
        let mut state = playing.clone();
        present(&mut state, false);
        assert_eq!(state, playing);
        let paused = PlayerState { track_state: VideoState::Paused, ..PlayerState::default() };
        let mut state = paused.clone();
        present(&mut state, true);
        assert_eq!(state, paused);
    }
}
