//! `--diagnose`: the running app measures itself, writes one text file next to
//! the executable and quits. It records memory after start, after scrolling and
//! after idling, frame times and CPU use. No personal data: numbers only.
//!
//! Scrolling is measured twice: smooth deltas in every frame on the current
//! page, then wheel notches (`Line` units, as a mouse sends them) on Home and
//! on the library's songs, where only the notches and egui's own smoothing ask
//! for frames.

use std::time::{Duration, Instant};

use ytm_host::FrameTimes;

const SCROLL_FROM: f64 = 8.0;
const SCROLL_TO: f64 = 18.0;
const HOME_NOTCHES_FROM: f64 = 20.0;
const LIST_FROM: f64 = 30.0;
/// Leaves the list time to load.
const LIST_NOTCHES_FROM: f64 = 35.0;
const QUIET_FROM: f64 = 45.0;
const IDLE_FROM: f64 = 46.0;
const IDLE_TO: f64 = 56.0;
/// A fast wheel: often enough that the scroll animation never ends.
const NOTCH_EVERY: f64 = 0.05;
/// Longer than this between two pictures is a pause, counted apart.
const GAP_MS: f64 = 250.0;
const REPORT: &str = "ytm-diagnose-report.txt";
/// Points per second of the injected wheel scrolling.
const SPEED: f32 = 600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Settle,
    Scroll,
    Home,
    List,
    Quiet,
    Idle,
    Done,
}

fn phase(seconds: f64) -> Phase {
    match seconds {
        s if s < SCROLL_FROM => Phase::Settle,
        s if s < SCROLL_TO => Phase::Scroll,
        s if s < LIST_FROM => Phase::Home,
        s if s < QUIET_FROM => Phase::List,
        s if s < IDLE_FROM => Phase::Quiet,
        s if s < IDLE_TO => Phase::Idle,
        _ => Phase::Done,
    }
}

/// A page the measurement wants shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// The Home page.
    Home,
    /// The library's songs.
    LongList,
}

/// What the window host measured while one phase scrolled.
#[derive(Default)]
struct Pictures {
    last: Option<Instant>,
    /// Milliseconds between new pictures.
    intervals: Vec<f64>,
    gaps: u32,
    times: Vec<FrameTimes>,
}

impl Pictures {
    fn add(&mut self, times: FrameTimes, now: Instant) {
        self.times.push(times);
        if !times.presented {
            return;
        }
        if let Some(last) = self.last.replace(now) {
            let ms = now.duration_since(last).as_secs_f64() * 1000.0;
            if ms > GAP_MS {
                self.gaps += 1;
            } else {
                self.intervals.push(ms);
            }
        }
    }

    /// Nothing without a host that measures (OpenGL).
    fn report(&self, lines: &mut Vec<String>) {
        if self.times.is_empty() {
            return;
        }
        let hz = self.times.iter().rev().map(|t| f64::from(t.refresh_hz)).find(|hz| *hz > 0.0);
        let presented = self.times.iter().filter(|t| t.presented).count();
        let span: f64 = self.intervals.iter().sum();
        lines.push(format!(
            "display_hz: {} | frames {} | new pictures {presented} | presented_fps {:.1}",
            hz.map_or_else(|| "-".into(), |hz| format!("{hz:.2}")),
            self.times.len(),
            self.intervals.len() as f64 / (span / 1000.0).max(0.001),
        ));
        lines.push(format!(
            "picture_interval_ms: {} | missed_vblanks {} | pauses over {GAP_MS:.0} ms {}",
            stats(&self.intervals),
            hz.map_or_else(|| "-".into(), |hz| missed(&self.intervals, hz).to_string()),
            self.gaps,
        ));
        type Part = fn(&FrameTimes) -> (f64, f64);
        let parts: [(&str, Part); 5] = [
            ("wait", |t| t.wait),
            ("ui", |t| t.ui),
            ("hash", |t| t.hash),
            ("draw", |t| t.draw),
            ("present", |t| t.present),
        ];
        for (name, part) in parts {
            let wall: Vec<f64> = self.times.iter().map(|t| part(t).0).collect();
            let used: Vec<f64> = self.times.iter().map(|t| part(t).1).collect();
            lines.push(format!("{name}: wall ms {} | cpu ms {}", stats(&wall), stats(&used)));
        }
        let vertices: Vec<f64> = self.times.iter().map(|t| t.vertices as f64).collect();
        lines.push(format!("vertices: {}", stats(&vertices)));
        let uploads: u32 = self.times.iter().map(|t| t.uploads).sum();
        lines.push(format!("texture_uploads: {uploads}"));
    }
}

/// Vertical syncs that showed no new picture, estimated from the intervals.
fn missed(intervals: &[f64], hz: f64) -> u64 {
    let period = 1000.0 / hz;
    intervals.iter().map(|ms| ((ms / period).round() as u64).saturating_sub(1)).sum()
}

/// The running measurement.
pub struct Diagnose {
    process_start: Instant,
    start: Option<Instant>,
    calls: u32,
    phase: Phase,
    cpu: (Instant, f64),
    last_frame: Option<Instant>,
    intervals: Vec<f64>,
    pictures: Pictures,
    page: Option<Page>,
    notches: u64,
    /// The thread that wakes the app for each notch, as the mouse would.
    ticking: bool,
    lines: Vec<String>,
    report: Option<std::path::PathBuf>,
}

impl Diagnose {
    /// `process_start` is taken as early in `main` as possible.
    pub fn new(process_start: Instant) -> Self {
        Self {
            process_start,
            start: None,
            calls: 0,
            phase: Phase::Settle,
            cpu: (Instant::now(), 0.0),
            last_frame: None,
            intervals: Vec::new(),
            pictures: Pictures::default(),
            page: None,
            notches: 0,
            ticking: false,
            lines: Vec::new(),
            report: None,
        }
    }

    /// Writes to this file only: never beside the executable or in the data folder.
    #[must_use]
    pub fn report_to(mut self, path: std::path::PathBuf) -> Self {
        self.report = Some(path);
        self
    }

    /// Records the host's per-part timing while scrolling.
    pub fn frame_times(&mut self, times: FrameTimes) {
        if self.scrolling().is_some() {
            self.pictures.add(times, Instant::now());
        }
    }

    /// The page to show now, asked once per change.
    pub fn take_page(&mut self) -> Option<Page> {
        self.page.take()
    }

    /// Seconds since this phase began to scroll, when it does.
    fn scrolling(&self) -> Option<f64> {
        let from = match self.phase {
            Phase::Scroll => SCROLL_FROM,
            Phase::Home => HOME_NOTCHES_FROM,
            Phase::List => LIST_NOTCHES_FROM,
            _ => return None,
        };
        let since = self.start?.elapsed().as_secs_f64() - from;
        (since >= 0.0).then_some(since)
    }

    /// Call during every frame: asks for the next one. A request made before
    /// the frame starts is dropped by the renderer, and the run would stall.
    pub fn wake(&mut self, ctx: &egui::Context) {
        if self.phase == Phase::Home
            && !self.ticking
            && let Some(start) = self.start
        {
            let ctx = ctx.clone();
            let every = Duration::from_secs_f64(NOTCH_EVERY);
            let spawned = std::thread::Builder::new().name("ytm-notches".into()).spawn(move || {
                while start.elapsed().as_secs_f64() < QUIET_FROM {
                    std::thread::sleep(every);
                    ctx.request_repaint();
                }
            });
            self.ticking = spawned.is_ok();
        }
        let t = self.start.map_or(0.0, |start| start.elapsed().as_secs_f64());
        let boundary = match self.phase {
            Phase::Settle if self.start.is_some() => SCROLL_FROM,
            Phase::Home if t < HOME_NOTCHES_FROM => HOME_NOTCHES_FROM,
            Phase::Home => LIST_FROM,
            Phase::List if t < LIST_NOTCHES_FROM => LIST_NOTCHES_FROM,
            Phase::List => QUIET_FROM,
            Phase::Quiet => IDLE_FROM,
            Phase::Idle => IDLE_TO,
            Phase::Done if self.lines.is_empty() => return,
            _ => 0.0,
        };
        ctx.request_repaint_after(Duration::from_secs_f64((boundary - t).max(0.0)));
    }

    /// Call before every frame; injects scrolling.
    /// `memory_line` supplies the app's attribution line. Returns `true` once,
    /// when the report is complete and the app should quit.
    pub fn before_frame(
        &mut self,
        input: &mut egui::RawInput,
        memory_line: impl Fn() -> String,
    ) -> bool {
        self.calls += 1;
        if self.calls == 1 {
            return false;
        }
        let now = Instant::now();
        let start = *self.start.get_or_insert_with(|| {
            self.lines.push(format!(
                "first_frame_ms: {:.0}",
                now.duration_since(self.process_start).as_secs_f64() * 1000.0
            ));
            now
        });
        let t = now.duration_since(start).as_secs_f64();
        let next = phase(t);
        while self.phase != next && self.phase != Phase::Done {
            self.leave(&memory_line);
        }
        match self.phase {
            Phase::Settle | Phase::Quiet | Phase::Idle => {}
            Phase::Scroll => {
                let step = self.interval(now);
                let down = ((t - SCROLL_FROM) / 2.0) as u32 % 2 == 0;
                let by = SPEED * step.min(0.05) as f32 * if down { -1.0 } else { 1.0 };
                wheel(input, egui::MouseWheelUnit::Point, by);
            }
            Phase::Home | Phase::List => {
                if let Some(since) = self.scrolling() {
                    self.interval(now);
                    let due = (since / NOTCH_EVERY) as u64;
                    if due > self.notches {
                        // A late frame gets one notch, not a burst.
                        self.notches = due;
                        let by = if since as u64 % 2 == 0 { -1.0 } else { 1.0 };
                        wheel(input, egui::MouseWheelUnit::Line, by);
                    }
                }
            }
            Phase::Done => {
                if self.lines.is_empty() {
                    return false;
                }
                self.write();
                return true;
            }
        }
        false
    }

    /// Seconds since the last scrolling frame, which is also recorded.
    fn interval(&mut self, now: Instant) -> f64 {
        let step =
            self.last_frame.replace(now).map_or(0.0, |last| now.duration_since(last).as_secs_f64());
        if step > 0.0 {
            self.intervals.push(step * 1000.0);
        }
        step
    }

    /// The figures of one scrolling phase, which are then forgotten.
    fn report_scroll(&mut self, name: &str, cpu: f64) {
        self.lines.push(format!("--- {name} ---"));
        self.lines.push(format!("cpu_scroll_pct: {cpu:.1}"));
        self.lines.push(format!("frame_interval_ms: {}", stats(&self.intervals)));
        std::mem::take(&mut self.pictures).report(&mut self.lines);
        self.intervals.clear();
        self.last_frame = None;
        self.notches = 0;
    }

    /// Records the figures of the phase that ends and enters the next one.
    fn leave(&mut self, memory_line: &impl Fn() -> String) {
        let mark = (Instant::now(), ytm_os::diag::process_cpu_seconds());
        let cpu = |since: (Instant, f64)| {
            (mark.1 - since.1) / mark.0.duration_since(since.0).as_secs_f64().max(0.001) * 100.0
        };
        self.phase = match self.phase {
            Phase::Settle => {
                self.lines.push(format!("after start: {}", memory_line()));
                Phase::Scroll
            }
            Phase::Scroll => {
                self.report_scroll("smooth deltas, current page", cpu(self.cpu));
                self.lines.push(format!("after scrolling: {}", memory_line()));
                self.page = Some(Page::Home);
                Phase::Home
            }
            Phase::Home => {
                self.report_scroll("wheel notches, Home", cpu(self.cpu));
                self.page = Some(Page::LongList);
                Phase::List
            }
            Phase::List => {
                self.report_scroll("wheel notches, long list", cpu(self.cpu));
                self.lines.push(format!("after the long list: {}", memory_line()));
                Phase::Quiet
            }
            Phase::Quiet => Phase::Idle,
            Phase::Idle => {
                self.lines.push(format!("cpu_idle_pct: {:.1}", cpu(self.cpu)));
                self.lines.push(format!("after 10 s idle: {}", memory_line()));
                Phase::Done
            }
            Phase::Done => Phase::Done,
        };
        self.cpu = mark;
    }

    fn write(&mut self) {
        self.lines.extend(ytm_host::last_display());
        let mut text = format!("ytm diagnose report\n{}\n", self.lines.join("\n"));
        if cfg!(windows) {
            text = text.replace('\n', "\r\n");
        }
        self.lines.clear();
        if let Some(path) = &self.report {
            if let Err(error) = append(path, &text) {
                ytm_log::warn!("could not write the diagnose report: {error}");
            }
            return;
        }
        let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(REPORT)));
        if beside.is_some_and(|path| append(&path, &text).is_ok()) {
            return;
        }
        let fallback = ytm_core::identity::data_dir().map(|d| d.join(REPORT));
        if fallback.is_none_or(|path| append(&path, &text).is_err()) {
            ytm_log::warn!("could not write the diagnose report:\n{text}");
        }
    }
}

fn wheel(input: &mut egui::RawInput, unit: egui::MouseWheelUnit, down_or_up: f32) {
    let centre = input.screen_rect.map_or(egui::pos2(640.0, 300.0), |r| r.center());
    input.events.push(egui::Event::PointerMoved(centre));
    input.events.push(egui::Event::MouseWheel {
        unit,
        delta: egui::vec2(0.0, down_or_up),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: egui::Modifiers::NONE,
    });
}

/// Appends, so runs with different renderers end up in the same file.
fn append(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(text.as_bytes())
}

fn stats(values: &[f64]) -> String {
    if values.is_empty() {
        return "-".into();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |percent: usize| sorted[(sorted.len() - 1) * percent / 100];
    format!(
        "mean {:.2}, p50 {:.2}, p95 {:.2}, p99 {:.2}, max {:.2}, n {}",
        sorted.iter().sum::<f64>() / sorted.len() as f64,
        at(50),
        at(95),
        at(99),
        at(100),
        sorted.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_report_file_is_the_only_output() {
        let path = std::env::temp_dir().join(format!("ytm-diagnose-test-{}", std::process::id()));
        let mut diagnose = Diagnose::new(Instant::now()).report_to(path.clone());
        diagnose.lines.push("first_frame_ms: 1".into());
        diagnose.write();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        assert!(text.contains("first_frame_ms: 1"));
    }

    #[test]
    fn phases_follow_the_schedule_and_stats_are_summarised() {
        let at = [0.0, 8.0, 18.0, 30.0, 45.0, 46.0, 56.0].map(phase);
        let expected = [
            Phase::Settle,
            Phase::Scroll,
            Phase::Home,
            Phase::List,
            Phase::Quiet,
            Phase::Idle,
            Phase::Done,
        ];
        assert_eq!(at, expected);
        assert_eq!(stats(&[]), "-");
        let three = "mean 2.00, p50 2.00, p95 2.00, p99 2.00, max 3.00, n 3";
        assert_eq!(stats(&[3.0, 1.0, 2.0]), three);
    }

    #[test]
    fn missed_vblanks_are_counted_from_the_intervals() {
        let period = 1000.0 / 144.0;
        assert_eq!(missed(&[period, period * 1.3, period * 0.7], 144.0), 0);
        assert_eq!(missed(&[period * 3.0, period * 2.0], 144.0), 3);
        assert_eq!(missed(&[1000.0 / 60.0, 50.0], 60.0), 2);
    }
}
