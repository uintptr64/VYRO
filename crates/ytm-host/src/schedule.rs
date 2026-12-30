//! When the next frame is due, and whether a close request ends the app.

use std::time::{Duration, Instant};

use crate::occlusion::COVERED_INTERVAL;

/// Shortest gap between frames that no vertical sync paces (hidden window).
pub const UNPACED_INTERVAL: Duration = Duration::from_millis(16);

/// Only a guard against a swap chain that does not block (a remote desktop, a
/// broken driver): far below any display's frame time.
const PRESENTED_FLOOR: Duration = Duration::from_millis(2);

/// Assumed when the system does not name the display's rate.
const DEFAULT_HZ: f32 = 60.0;

/// Shortest gap from the moment a frame stopped waiting for the display to the
/// start of the next.
///
/// A presented frame must not add a timer of its own on top of the vertical
/// sync: any floor near or above the refresh period skips vblanks (15 ms is
/// two or three of them at 144 Hz). A frame that presented nothing has no
/// vertical sync to pace it, so it gets one refresh: a mouse moving over one
/// widget costs at most one UI pass per refresh, and all the moves since the
/// last pass are taken together. Wheel, button and key input is held to the
/// same rate; after an unchanged frame it can wait up to one refresh.
pub fn frame_floor(covered: bool, paced: bool, presented: bool, refresh_hz: f32) -> Duration {
    match (covered, paced, presented) {
        (true, _, _) => COVERED_INTERVAL,
        (false, false, _) => UNPACED_INTERVAL,
        (false, true, true) => PRESENTED_FLOOR,
        (false, true, false) => {
            let hz = if refresh_hz >= 1.0 { refresh_hz.clamp(30.0, 500.0) } else { DEFAULT_HZ };
            Duration::from_secs_f32(1.0 / hz)
        }
    }
}

/// egui's time for each frame, moved onto the display's refresh grid.
///
/// Scrolling and transitions move by the time between frames, and a frame wakes
/// a little earlier or later than the refresh it will be shown at: unsnapped,
/// that wobble is visible as uneven steps.
#[derive(Debug, Default)]
pub struct FrameClock {
    last: Option<f64>,
}

impl FrameClock {
    /// `real` is the clock in seconds. A time close to a whole number of
    /// refreshes after the last frame becomes exactly that; any other (a pause,
    /// a variable refresh rate, an unknown one) is left as it is.
    pub fn time(&mut self, real: f64, refresh_hz: f32) -> f64 {
        let mut time = real;
        if let Some(last) = self.last {
            if refresh_hz >= 1.0 {
                let period = 1.0 / f64::from(refresh_hz);
                let refreshes = ((real - last) / period).round();
                let off = (real - last - refreshes * period).abs();
                if (1.0..=4.0).contains(&refreshes) && off < period * 0.25 {
                    time = last + refreshes * period;
                }
            }
            time = time.max(last);
        }
        self.last = Some(time);
        time
    }
}

/// Largest sync interval Direct3D's `Present`/`Present1` accepts (DXGI
/// `SyncInterval` is 0..=4; larger values fail with `DXGI_MSG_IDXGISwapChain_Present_SyncIntervalOOB`).
pub const MAX_SYNC_INTERVAL: u32 = 4;

/// How an animation step that wants to be `wanted` apart is presented: the
/// refreshes each picture stays on screen, and how long to sleep from the start
/// of one step to the start of the next.
///
/// With vertical sync the sleep ends half a refresh early: the wait for the
/// swap chain then lines the step up with the display, which keeps the pictures
/// evenly spaced whatever the timer does. Slow animations (more than
/// [`MAX_SYNC_INTERVAL`] refreshes apart) present with a sync interval of one
/// refresh and let the timer space the steps, because DXGI rejects a larger
/// `SyncInterval`. Without vertical sync, or with no known refresh rate, the
/// timer alone paces.
pub fn animation_pace(paced: bool, refresh_hz: f32, wanted: Duration) -> (u32, Duration) {
    if !paced || refresh_hz < 1.0 {
        return (1, wanted);
    }
    let refreshes = (refresh_hz * wanted.as_secs_f32()).round().max(1.0);
    if refreshes <= MAX_SYNC_INTERVAL as f32 {
        (refreshes as u32, Duration::from_secs_f32((refreshes - 0.5) / refresh_hz))
    } else {
        (1, wanted)
    }
}

/// The single pending frame deadline. Child viewports repaint with the root.
#[derive(Debug, Default)]
pub struct Schedule {
    due: Option<Instant>,
}

impl Schedule {
    /// Asks for a frame after `delay`; the earliest request wins.
    pub fn request(&mut self, now: Instant, delay: Duration) {
        // egui uses `Duration::MAX` for "never".
        if let Some(at) = now.checked_add(delay) {
            self.due = Some(self.due.map_or(at, |due| due.min(at)));
        }
    }

    /// Forgets the pending frame, at the start of drawing one.
    pub fn clear(&mut self) {
        self.due = None;
    }

    /// The pending deadline, never earlier than `not_before`.
    pub fn deadline(&self, not_before: Option<Instant>) -> Option<Instant> {
        self.due.map(|due| not_before.map_or(due, |floor| due.max(floor)))
    }
}

/// The app exits when the root window was asked to close and the frame that saw
/// the request did not cancel it.
pub fn should_exit(close_requested: bool, commands: &[egui::ViewportCommand]) -> bool {
    close_requested && !commands.contains(&egui::ViewportCommand::CancelClose)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earliest_request_wins_and_never_is_ignored() {
        let now = Instant::now();
        let mut s = Schedule::default();
        s.request(now, Duration::MAX);
        assert_eq!(s.deadline(None), None);
        s.request(now, Duration::from_secs(30));
        s.request(now, Duration::from_secs(2));
        s.request(now, Duration::from_secs(9));
        assert_eq!(s.deadline(None), Some(now + Duration::from_secs(2)));
        let floor = now + Duration::from_secs(5);
        assert_eq!(s.deadline(Some(floor)), Some(floor));
        s.clear();
        assert_eq!(s.deadline(Some(floor)), None);
    }

    #[test]
    fn a_delay_is_honoured_and_an_idle_app_draws_nothing() {
        let now = Instant::now();
        let mut s = Schedule::default();
        assert_eq!(s.deadline(Some(now)), None, "paused: nothing asked, no frame");
        s.request(now, Duration::from_millis(500));
        let floor = Some(now + Duration::from_millis(15));
        assert_eq!(s.deadline(floor), Some(now + Duration::from_millis(500)));
        s.clear();
        s.request(now, Duration::ZERO);
        assert_eq!(s.deadline(floor), floor, "an animation waits for the cap");
    }

    /// One second on a fake display with one frame queued at most. A frame
    /// starts when asked for and allowed, waits until the previous picture is on
    /// screen, works for 3 ms and, when its picture changed, is shown at the next
    /// free vblank. A 1000 Hz mouse asks every millisecond; `scrolling`, egui
    /// asks again at once. `changes` gets the frame's number and time. Returns
    /// the UI passes and the vblanks that showed a new picture.
    fn one_second(
        hz: u32,
        scrolling: bool,
        mut changes: impl FnMut(u32, Duration) -> bool,
        floor: impl Fn(bool) -> Duration,
    ) -> (u32, Vec<u128>) {
        let period = Duration::from_secs(1).as_nanos() / u128::from(hz);
        let origin = Instant::now();
        let at = |nanos: u128| origin + Duration::from_nanos(nanos as u64);
        let (mut now, mut queued, mut waited) = (origin, 0u128, false);
        let (mut schedule, mut not_before) = (Schedule::default(), None);
        let (mut passes, mut shown) = (0, Vec::new());
        loop {
            let next_move = Duration::from_millis((now - origin).as_millis() as u64 + 1);
            let delay =
                if scrolling { Duration::ZERO } else { next_move.saturating_sub(now - origin) };
            schedule.request(now, delay);
            now = now.max(schedule.deadline(not_before).unwrap_or(now));
            if now - origin >= Duration::from_secs(1) {
                return (passes, shown);
            }
            if !waited {
                now = now.max(at(period * queued));
                waited = true;
            }
            let worked = now;
            schedule.clear();
            let changed = changes(passes, worked - origin);
            passes += 1;
            now += Duration::from_millis(3);
            if changed {
                queued = (now - origin).as_nanos().div_ceil(period).max(queued + 1);
                shown.push(queued);
                waited = false;
            }
            not_before = Some(worked + floor(changed));
        }
    }

    /// A song playing: its clock changes the picture twice in this second.
    fn song() -> impl FnMut(u32, Duration) -> bool {
        let mut last = None;
        move |_, at| last.replace(at.as_millis() / 500) != Some(at.as_millis() / 500)
    }

    fn paced(hz: u32) -> impl Fn(bool) -> Duration {
        move |presented| frame_floor(false, true, presented, hz as f32)
    }

    /// The old pacing: 15 ms after every frame.
    fn old(_: bool) -> Duration {
        Duration::from_millis(15)
    }

    fn every_vblank(shown: &[u128]) -> bool {
        shown.windows(2).all(|w| w[1] - w[0] == 1)
    }

    #[test]
    fn scrolling_shows_a_frame_every_vblank() {
        for hz in [60, 75, 120, 144, 165] {
            let (_, shown) = one_second(hz, true, |_, _| true, paced(hz));
            assert!(every_vblank(&shown), "{hz} Hz: {shown:?}");
        }
        // What the old floor did at 144 Hz: two or three vblanks a picture.
        let (_, shown) = one_second(144, true, |_, _| true, old);
        assert!((60..=70).contains(&shown.len()), "{}", shown.len());
    }

    #[test]
    fn a_moving_mouse_costs_one_pass_per_refresh_at_most() {
        for hz in [60, 144] {
            let at_most = hz + 1;
            let (passes, shown) = one_second(hz, false, |_, _| false, paced(hz));
            assert!(passes <= at_most && shown.is_empty(), "{hz} Hz still: {passes}");
            let (passes, shown) = one_second(hz, false, song(), paced(hz));
            assert!(passes <= at_most, "{hz} Hz song: {passes}");
            assert_eq!(shown.len(), 2);
            // Scrolling, with or without a song: every pass is a new picture.
            let (passes, shown) = one_second(hz, true, |_, _| true, paced(hz));
            assert!(passes <= at_most, "{hz} Hz scrolling: {passes}");
            assert!(shown.len() as u32 >= hz - 1 && every_vblank(&shown));
        }
    }

    /// The price of one pass per refresh: were every other frame unchanged, the
    /// next one would miss the vblank after it. Half a refresh would not, but
    /// runs up to two passes a refresh.
    #[test]
    fn an_unchanged_frame_costs_the_next_one_its_vblank() {
        for hz in [60, 144] {
            let (_, shown) = one_second(hz, true, |frame, _| frame % 2 == 0, paced(hz));
            let half = hz as usize / 2;
            assert!((half - 1..=half + 1).contains(&shown.len()), "{}", shown.len());
        }
    }

    #[test]
    fn frames_without_a_present_are_still_capped() {
        let period = |hz: f32| Duration::from_secs_f32(1.0 / hz);
        assert_eq!(frame_floor(false, true, false, 144.0), period(144.0));
        assert_eq!(frame_floor(false, true, false, 0.0), period(60.0));
        assert_eq!(frame_floor(false, true, false, 1.0), period(30.0));
        assert_eq!(frame_floor(false, false, true, 144.0), UNPACED_INTERVAL);
        assert_eq!(frame_floor(true, true, true, 144.0), COVERED_INTERVAL);
    }

    #[test]
    fn playback_reports_twice_a_second_make_120_frames_a_minute() {
        let start = Instant::now();
        let mut s = Schedule::default();
        let (mut now, mut frames) = (start, 0);
        for report in 1..=120u32 {
            s.request(now, start + Duration::from_millis(500) * report - now);
            now = s.deadline(Some(now)).unwrap_or(now);
            frames += 1;
            s.clear();
        }
        assert_eq!((frames, now - start), (120, Duration::from_secs(60)));
    }

    /// Steps on a fake display with one picture queued: the vblanks that showed
    /// a new one, with the timer waking up to 1.5 ms late.
    fn steps(hz: u32, wanted: Duration) -> Vec<u128> {
        let period = Duration::from_secs(1).as_nanos() / u128::from(hz);
        let (interval, sleep) = animation_pace(true, hz as f32, wanted);
        let (mut now, mut shown) = (0u128, Vec::<u128>::new());
        for step in 0..600u128 {
            // The wait ends when the last picture reached the screen.
            now = now.max(shown.last().map_or(0, |at| at * period));
            let started = now;
            let drawn = started + 300_000;
            let free = shown.last().map_or(0, |at| at + u128::from(interval));
            shown.push(drawn.div_ceil(period).max(free));
            now = started + sleep.as_nanos() + (step * 7919 % 1500) * 1000;
        }
        shown.split_off(10)
    }

    #[test]
    fn animation_steps_are_evenly_spaced_near_sixty_a_second() {
        let sixty = Duration::from_secs_f64(1.0 / 60.0);
        for (hz, refreshes) in [(60, 1), (75, 1), (120, 2), (144, 2), (165, 3), (240, 4)] {
            let shown = steps(hz, sixty);
            assert!(
                shown.windows(2).all(|w| w[1] - w[0] == refreshes),
                "{hz} Hz: {:?}",
                &shown[..12]
            );
        }
        assert_eq!(animation_pace(false, 144.0, sixty), (1, sixty));
        assert_eq!(animation_pace(true, 0.0, sixty), (1, sixty));
    }

    #[test]
    fn slow_animation_steps_keep_their_interval_on_the_refresh_grid() {
        let eighth = Duration::from_secs_f64(1.0 / 8.0);
        for (hz, refreshes) in [(60, 7.5_f64), (75, 9.375), (120, 15.0), (144, 18.0), (240, 30.0)] {
            let (interval, _) = animation_pace(true, hz as f32, eighth);
            assert!(
                (1..=MAX_SYNC_INTERVAL).contains(&interval),
                "{hz} Hz: sync interval {interval} exceeds the DXGI maximum"
            );
            let shown = steps(hz, eighth);
            let mean = (shown[shown.len() - 1] - shown[0]) as f64 / (shown.len() - 1) as f64;
            assert!(
                (mean - refreshes).abs() < 0.5,
                "{hz} Hz: mean spacing {mean:.2} refreshes, wanted {refreshes}: {:?}",
                &shown[..12]
            );
            assert!(shown.windows(2).all(|w| w[1] - w[0] >= 1), "{hz} Hz: {:?}", &shown[..12]);
        }
    }

    #[test]
    fn present_sync_interval_never_exceeds_the_dxgi_maximum() {
        for hz in [24.0_f32, 30.0, 60.0, 75.0, 120.0, 144.0, 165.0, 240.0, 360.0] {
            for secs in [0.5, 0.25, 1.0 / 30.0, 1.0 / 60.0, 1.0 / 8.0] {
                let (interval, sleep) = animation_pace(true, hz, Duration::from_secs_f64(secs));
                assert!(
                    (1..=MAX_SYNC_INTERVAL).contains(&interval),
                    "{hz} Hz, {secs}s: sync interval {interval} exceeds the DXGI maximum"
                );
                assert!(sleep > Duration::ZERO, "{hz} Hz, {secs}s: no sleep between steps");
            }
        }
    }

    #[test]
    fn frame_times_land_on_the_refresh_grid() {
        let period = 1.0 / 144.0;
        let mut clock = FrameClock::default();
        let mut last = clock.time(10.0, 144.0);
        let mut vblank = 0;
        for frame in 1..500u32 {
            // Every 50th frame misses a refresh; each wakes up to 1.2 ms late.
            let refreshes = if frame % 50 == 0 { 2 } else { 1 };
            vblank += refreshes;
            let late = f64::from(frame * 7 % 5) * 0.0003;
            let time = clock.time(10.0 + f64::from(vblank) * period + late, 144.0);
            let dt = time - last;
            assert!((dt - f64::from(refreshes) * period).abs() < 1e-9, "{frame}: {dt}");
            last = time;
        }
    }

    #[test]
    fn frame_times_off_the_grid_stay_real() {
        let mut clock = FrameClock::default();
        assert_eq!(clock.time(1.0, 144.0), 1.0);
        // Variable refresh: 10 ms is not near a multiple of 6.9.
        assert_eq!(clock.time(1.010, 144.0), 1.010);
        assert_eq!(clock.time(3.0, 144.0), 3.0, "after a pause");
        assert_eq!(clock.time(3.001, 0.0), 3.001, "rate unknown");
        assert_eq!(clock.time(2.9, 144.0), 3.001, "never backwards");
    }

    #[test]
    fn close_can_be_cancelled() {
        assert!(should_exit(true, &[]));
        assert!(!should_exit(true, &[egui::ViewportCommand::CancelClose]));
        assert!(!should_exit(false, &[]));
    }
}
