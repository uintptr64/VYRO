//! The timing state machine behind Discord presence.
//!
//! Split from the socket runtime so every timing rule (1000 ms debounce, 30 s pause
//! clear, 5 s reconnect delay, 30 retries, update trigger conditions) can be driven by a
//! fake clock in tests without sleeping. The runtime feeds it `now_ms` from a clock and
//! turns its [`Action`]s into socket frames.

use std::time::Duration;

use ytm_core::{PlaybackSignal, PlayerState, Track, VideoState};

use crate::activity::{Activity, build_activity};
use crate::{DEBOUNCE, MAX_RETRIES, PAUSE_CLEAR_DELAY, RETRY_DELAY};

/// Configurable timings. Production always uses [`Timings::default`], which pins the
/// spec constants; tests shorten them to avoid sleeping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    /// Presence push debounce (spec: 1000 ms).
    pub debounce: Duration,
    /// Clear delay after playback stops (spec: 30 s).
    pub pause_clear: Duration,
    /// Delay between reconnect attempts (spec: 5 s).
    pub retry_delay: Duration,
    /// Attempts before reporting failure (spec: 30).
    pub max_retries: u32,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            debounce: DEBOUNCE,
            pause_clear: PAUSE_CLEAR_DELAY,
            retry_delay: RETRY_DELAY,
            max_retries: MAX_RETRIES,
        }
    }
}

/// What the runtime should do because of a state-machine transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Try to open the Discord IPC connection now.
    Connect,
    /// Send a `SET_ACTIVITY` frame carrying this activity.
    SetActivity(Box<Activity>),
    /// Send an empty `SET_ACTIVITY` frame (clears the presence).
    ClearActivity,
}

/// Pure timing/presence logic for one enabled lifetime of the integration.
pub struct PresenceMachine {
    timings: Timings,
    connected: bool,
    failed: bool,
    retries: u32,
    video_state: VideoState,
    track: Option<Track>,
    progress: i64,
    debounce_at: Option<u64>,
    pause_at: Option<u64>,
    retry_at: Option<u64>,
}

impl PresenceMachine {
    /// Creates a disabled machine using `timings`.
    pub fn new(timings: Timings) -> Self {
        Self {
            timings,
            connected: false,
            failed: false,
            retries: 0,
            video_state: VideoState::Unknown,
            track: None,
            progress: 0,
            debounce_at: None,
            pause_at: None,
            retry_at: None,
        }
    }

    /// Whether the "Discord connection could not be established" flag is raised.
    pub fn connection_failed(&self) -> bool {
        self.failed
    }

    /// Enabling starts the first connection attempt immediately.
    pub fn start(&mut self) -> Vec<Action> {
        self.connected = false;
        self.failed = false;
        self.retries = 0;
        self.debounce_at = None;
        self.pause_at = None;
        self.retry_at = None;
        vec![Action::Connect]
    }

    /// The handshake was sent: presence is now ready to publish and retries reset.
    pub fn on_connected(&mut self) {
        self.connected = true;
        self.failed = false;
        self.retries = 0;
        self.retry_at = None;
    }

    /// A connect attempt failed or an open connection closed.
    ///
    /// Schedules the next attempt 5 s later; after the 30th retry has failed the
    /// failure flag is raised and no further attempts are made.
    pub fn on_connection_failed(&mut self, now_ms: u64) {
        self.connected = false;
        if self.retries >= self.timings.max_retries {
            self.failed = true;
            self.retry_at = None;
            return;
        }
        self.retries += 1;
        self.retry_at = Some(now_ms.saturating_add(duration_ms(self.timings.retry_delay)));
    }

    /// Handles one player-state report.
    pub fn on_state(&mut self, now_ms: u64, state: &PlayerState) -> Vec<Action> {
        if !self.connected {
            return Vec::new();
        }
        let Some(track) = &state.track else {
            // No track at all: clear immediately. Any pending debounced push belongs to
            // the old track and is cancelled so it cannot resurrect the presence.
            self.track = None;
            self.video_state = VideoState::Unknown;
            self.progress = 0;
            self.debounce_at = None;
            self.pause_at = None;
            return vec![Action::ClearActivity];
        };

        let old_state = self.video_state;
        let old_id = self.track.as_ref().map(|track| track.id.clone());
        let old_progress = self.progress;
        let new_progress = state.video_progress.floor() as i64;

        self.video_state = state.track_state;
        self.track = Some(track.clone());
        self.progress = new_progress;

        let changed = old_state != self.video_state
            || old_id.as_deref() != Some(track.id.as_str())
            || (new_progress - old_progress).abs() > 1
            || old_progress > new_progress;
        if track.metadata_filled && changed {
            // A second call while the debounce is pending is dropped, not rescheduled
            // (the timer reads the latest state when it fires).
            if self.debounce_at.is_none() {
                self.debounce_at = Some(now_ms.saturating_add(duration_ms(self.timings.debounce)));
            }
        }

        // Every state report resets the pause timer: a playing report cancels it, any
        // other state re-arms it for 30 s from now.
        self.pause_at = None;
        if !state.track_state.is_playing() {
            self.pause_at = Some(now_ms.saturating_add(duration_ms(self.timings.pause_clear)));
        }
        Vec::new()
    }

    /// Playback signals do not affect Discord presence.
    pub fn on_signal(&mut self, _signal: PlaybackSignal) -> Vec<Action> {
        Vec::new()
    }

    /// The earliest pending timer deadline, if any.
    pub fn next_deadline(&self) -> Option<u64> {
        [self.debounce_at, self.pause_at, self.retry_at].into_iter().flatten().min()
    }

    /// Fires every timer whose deadline has passed by `now_ms`.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<Action> {
        let mut actions = Vec::new();
        loop {
            let next = [
                self.debounce_at.map(|at| (at, Timer::Debounce)),
                self.pause_at.map(|at| (at, Timer::Pause)),
                self.retry_at.map(|at| (at, Timer::Retry)),
            ]
            .into_iter()
            .flatten()
            .filter(|(at, _)| *at <= now_ms)
            .min_by_key(|(at, _)| *at);
            let Some((_, timer)) = next else { break };
            match timer {
                Timer::Debounce => {
                    self.debounce_at = None;
                    if let Some(track) = &self.track {
                        let activity =
                            build_activity(track, self.video_state, self.progress, now_ms as i64);
                        actions.push(Action::SetActivity(Box::new(activity)));
                    } else {
                        actions.push(Action::ClearActivity);
                    }
                }
                Timer::Pause => {
                    self.pause_at = None;
                    actions.push(Action::ClearActivity);
                }
                Timer::Retry => {
                    self.retry_at = None;
                    actions.push(Action::Connect);
                }
            }
        }
        actions
    }

    /// Resets all timers, counters and cached presence state when the integration is
    /// disabled. The cache is cleared so re-enabling publishes the current track even if
    /// it has not changed (the original kept stale progress and could stay blank after
    /// the settings "Retry" button re-enabled the integration).
    pub fn on_disabled(&mut self) {
        self.connected = false;
        self.failed = false;
        self.retries = 0;
        self.video_state = VideoState::Unknown;
        self.track = None;
        self.progress = 0;
        self.debounce_at = None;
        self.pause_at = None;
        self.retry_at = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Timer {
    Debounce,
    Pause,
    Retry,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::models::Thumbnail;

    const T0: u64 = 1_700_000_000_000;

    fn track(id: &str, duration: u32) -> Track {
        let mut track = Track::placeholder(id);
        track.title = "Song".into();
        track.author = "Artist".into();
        track.channel_id = "UC1".into();
        track.thumbnails = vec![Thumbnail::new("https://img/cover.jpg")];
        track.duration_seconds = duration;
        track.metadata_filled = true;
        track
    }

    fn playing(track: Track, progress: f64) -> PlayerState {
        PlayerState {
            track_state: VideoState::Playing,
            video_progress: progress,
            track: Some(track),
            ..PlayerState::default()
        }
    }

    fn connected_machine() -> PresenceMachine {
        let mut machine = PresenceMachine::new(Timings::default());
        assert_eq!(machine.start(), vec![Action::Connect]);
        machine.on_connected();
        machine
    }

    #[test]
    fn default_timings_pin_the_spec_constants() {
        let timings = Timings::default();
        assert_eq!(timings.debounce, Duration::from_millis(1000));
        assert_eq!(timings.pause_clear, Duration::from_secs(30));
        assert_eq!(timings.retry_delay, Duration::from_secs(5));
        assert_eq!(timings.max_retries, 30);
    }

    #[test]
    fn initial_connect_failure_retries_every_five_seconds_thirty_times_then_fails() {
        let mut machine = PresenceMachine::new(Timings::default());
        assert_eq!(machine.start(), vec![Action::Connect]);
        let mut now = T0;
        machine.on_connection_failed(now);
        assert!(!machine.connection_failed());
        let mut attempts = 1; // the initial Connect action
        for retry in 1..=MAX_RETRIES {
            assert_eq!(machine.next_deadline(), Some(now + 5_000), "retry {retry}");
            assert!(machine.on_tick(now + 4_999).is_empty());
            now += 5_000;
            let actions = machine.on_tick(now);
            assert_eq!(actions, vec![Action::Connect], "retry {retry}");
            attempts += 1;
            machine.on_connection_failed(now);
            if retry < MAX_RETRIES {
                assert!(!machine.connection_failed());
            }
        }
        assert_eq!(attempts, MAX_RETRIES + 1);
        assert_eq!(now, T0 + 150_000);
        assert!(machine.connection_failed());
        assert_eq!(machine.next_deadline(), None);
        assert!(machine.on_tick(now + 1_000_000).is_empty());
    }

    #[test]
    fn successful_connect_resets_retries_and_clears_the_failure_flag() {
        let mut machine = PresenceMachine::new(Timings::default());
        machine.start();
        machine.on_connection_failed(T0);
        machine.on_connection_failed(T0 + 5_000);
        machine.on_connected();
        assert!(!machine.connection_failed());
        assert_eq!(machine.next_deadline(), None);
        // A later close starts over at the first retry delay again.
        machine.on_connection_failed(T0 + 20_000);
        assert_eq!(machine.next_deadline(), Some(T0 + 25_000));
        // Reaching the limit after a successful connection still needs all 30 retries.
        let mut now = T0 + 25_000;
        machine.on_tick(now);
        for _ in 2..=MAX_RETRIES {
            machine.on_connection_failed(now);
            now = machine.next_deadline().unwrap();
            assert_eq!(machine.on_tick(now), vec![Action::Connect]);
        }
        machine.on_connection_failed(now);
        assert!(machine.connection_failed());
        assert_eq!(machine.next_deadline(), None);
    }

    #[test]
    fn presence_push_is_debounced_by_one_second() {
        let mut machine = connected_machine();
        let state = playing(track("v1", 200), 10.0);
        assert!(machine.on_state(T0, &state).is_empty());
        assert_eq!(machine.next_deadline(), Some(T0 + 1000));
        assert!(machine.on_tick(T0 + 999).is_empty());
        let actions = machine.on_tick(T0 + 1000);
        assert_eq!(actions.len(), 1);
        let Action::SetActivity(activity) = &actions[0] else { panic!("expected activity") };
        assert_eq!(activity.details, "Song");
        assert_eq!(activity.timestamps.start, Some((T0 + 1000) as i64 - 10_000));
        assert_eq!(activity.timestamps.end, Some((T0 + 1000) as i64 + (200 - 10) * 1000));
        // The timer is consumed; no repeat.
        assert!(machine.on_tick(T0 + 5000).is_empty());
        assert_eq!(machine.next_deadline(), None);
    }

    #[test]
    fn a_second_call_during_the_debounce_is_dropped_and_not_rescheduled() {
        let mut machine = connected_machine();
        machine.on_state(T0, &playing(track("v1", 200), 10.0));
        // Another change 500 ms later (big progress jump) is dropped as a call but the
        // stored state is updated, so the single timer fires with the latest values.
        machine.on_state(T0 + 500, &playing(track("v1", 200), 40.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 1000));
        assert!(machine.on_tick(T0 + 999).is_empty());
        let actions = machine.on_tick(T0 + 1000);
        assert_eq!(actions.len(), 1);
        let Action::SetActivity(activity) = &actions[0] else { panic!("expected activity") };
        assert_eq!(activity.timestamps.start, Some((T0 + 1000) as i64 - 40_000));
        assert!(machine.on_tick(T0 + 2000).is_empty());
    }

    #[test]
    fn metadata_incomplete_never_updates_until_a_real_change_arrives() {
        let mut machine = connected_machine();

        // No full metadata: never updates even though state and progress are stored.
        let mut partial = track("v1", 200);
        partial.metadata_filled = false;
        machine.on_state(T0, &playing(partial, 30.0));
        assert_eq!(machine.next_deadline(), None);

        // Full metadata with the identical id/state/progress is not a change either
        // (the original stored partial state too).
        machine.on_state(T0 + 100, &playing(track("v1", 200), 30.0));
        assert_eq!(machine.next_deadline(), None);

        // A real change while metadata is complete does trigger.
        machine.on_state(T0 + 200, &playing(track("v1", 200), 32.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 1200));
    }

    #[test]
    fn update_triggers_are_state_id_delta_and_rewind() {
        // delta exactly 1 is ignored; > 1 triggers
        let mut machine = connected_machine();
        machine.on_state(T0, &playing(track("v1", 200), 10.0));
        machine.on_tick(T0 + 1000);

        machine.on_state(T0 + 2000, &playing(track("v1", 200), 11.0));
        assert_eq!(machine.next_deadline(), None, "delta of 1 s must not trigger");

        machine.on_state(T0 + 3000, &playing(track("v1", 200), 13.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 4000), "delta of 2 s triggers");
        machine.on_tick(T0 + 4000);

        // Rewind by exactly 1 s triggers (progress went backwards).
        machine.on_state(T0 + 5000, &playing(track("v1", 200), 12.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 6000), "rewind triggers");
        machine.on_tick(T0 + 6000);

        // Paused -> Playing state change triggers even if nothing else moved.
        let mut paused = playing(track("v1", 200), 12.0);
        paused.track_state = VideoState::Paused;
        machine.on_state(T0 + 7000, &paused);
        // The paused state change triggered a debounce (1000 ms) and armed the 30 s
        // pause timer; the earliest deadline is the debounce.
        assert_eq!(machine.next_deadline(), Some(T0 + 8000), "debounce armed");
        assert_eq!(machine.on_tick(T0 + 8000).len(), 1, "state change triggers push");
        assert_eq!(machine.next_deadline(), Some(T0 + 7000 + 30_000), "pause timer armed");
        machine.on_state(T0 + 9000, &playing(track("v1", 200), 12.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 10_000));
        machine.on_tick(T0 + 10_000);

        // A different id triggers even when everything else matches.
        machine.on_state(T0 + 11_000, &playing(track("v2", 200), 12.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 12_000));
    }

    #[test]
    fn pause_clears_after_thirty_seconds_and_resume_cancels_it() {
        let mut machine = connected_machine();
        machine.on_state(T0, &playing(track("v1", 200), 10.0));
        machine.on_tick(T0 + 1000);

        let mut paused = playing(track("v1", 200), 10.0);
        paused.track_state = VideoState::Paused;
        // The pause report schedules a debounced presence update (paused image) and a
        // clear 30 s later.
        machine.on_state(T0 + 2000, &paused);
        assert_eq!(machine.on_tick(T0 + 3000).len(), 1);
        assert!(machine.on_tick(T0 + 31_999).is_empty());
        let actions = machine.on_tick(T0 + 32_000);
        assert_eq!(actions, vec![Action::ClearActivity]);

        // Resume before the deadline cancels the clear. A paused report with a larger
        // progress (a seek while paused) triggers a paused push and re-arms the timer.
        let paused_after_seek = playing(track("v1", 200), 12.0);
        let mut paused_after_seek = paused_after_seek;
        paused_after_seek.track_state = VideoState::Paused;
        machine.on_state(T0 + 40_000, &paused_after_seek);
        assert_eq!(machine.on_tick(T0 + 41_000).len(), 1); // paused presence push
        machine.on_state(T0 + 50_000, &playing(track("v1", 200), 12.0));
        assert_eq!(machine.on_tick(T0 + 51_000).len(), 1); // playing presence push
        // 40_000 + 30 s has passed, but the resume cancelled the clear.
        assert!(machine.on_tick(T0 + 80_000).is_empty());
        assert_eq!(machine.next_deadline(), None);
    }

    #[test]
    fn a_track_removed_clears_immediately_and_cancels_pending_timers() {
        let mut machine = connected_machine();
        machine.on_state(T0, &playing(track("v1", 200), 10.0));
        let empty = PlayerState { track_state: VideoState::Paused, ..PlayerState::default() };
        assert_eq!(machine.on_state(T0 + 500, &empty), vec![Action::ClearActivity]);
        // The pending 1 s debounce must not fire after the clear.
        assert_eq!(machine.next_deadline(), None);
        assert!(machine.on_tick(T0 + 10_000).is_empty());
    }

    #[test]
    fn state_reports_while_disconnected_are_ignored() {
        let mut machine = PresenceMachine::new(Timings::default());
        machine.start();
        machine.on_connection_failed(T0);
        assert!(machine.on_state(T0 + 100, &playing(track("v1", 200), 10.0)).is_empty());
        assert_eq!(machine.next_deadline(), Some(T0 + 5000), "only the retry timer exists");
    }

    #[test]
    fn disable_clears_timers_retries_and_cached_presence() {
        let mut machine = connected_machine();
        machine.on_state(T0, &playing(track("v1", 200), 10.0));
        machine.on_connection_failed(T0 + 100);
        machine.on_disabled();
        assert!(!machine.connection_failed());
        assert_eq!(machine.next_deadline(), None);
        // Reconnecting starts fresh: the same track must trigger a push again.
        machine.start();
        machine.on_connected();
        machine.on_state(T0 + 5000, &playing(track("v1", 200), 10.0));
        assert_eq!(machine.next_deadline(), Some(T0 + 6000));
    }
}
