//! Which frames are worth presenting, and what asked for them.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use egui::ClippedPrimitive;
use egui::epaint::Primitive;

/// How often the counts are logged.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// Everything that decides what a window would show. `None`: it cannot be told
/// (a paint callback), so the frame must be presented.
pub fn fingerprint<'a>(
    size: [u32; 2],
    pixels_per_point: f32,
    textures: u64,
    primitives: impl IntoIterator<Item = &'a ClippedPrimitive>,
) -> Option<u64> {
    let mut hash = DefaultHasher::new();
    (size, pixels_per_point.to_bits(), textures).hash(&mut hash);
    let bits = |a: f32, b: f32| (u64::from(a.to_bits()) << 32) | u64::from(b.to_bits());
    for primitive in primitives {
        let clip = primitive.clip_rect;
        (bits(clip.min.x, clip.min.y), bits(clip.max.x, clip.max.y)).hash(&mut hash);
        let Primitive::Mesh(mesh) = &primitive.primitive else {
            return None;
        };
        (mesh.texture_id, &mesh.indices).hash(&mut hash);
        for vertex in &mesh.vertices {
            (bits(vertex.pos.x, vertex.pos.y), bits(vertex.uv.x, vertex.uv.y)).hash(&mut hash);
            vertex.color.to_array().hash(&mut hash);
        }
    }
    Some(hash.finish())
}

/// A source path without the build machine's directories.
fn short(file: &str) -> &str {
    let at = file.rfind("crates").or_else(|| file.rfind("src")).map(|at| &file[at..]);
    at.unwrap_or_else(|| file.rsplit(['/', '\\']).next().unwrap_or(file))
}

/// Counts for one log line.
#[derive(Debug, Default)]
pub struct FrameStats {
    since: Option<Instant>,
    frames: u32,
    presented: u32,
    /// Animation steps drawn without the UI: all, those presented as only
    /// their rectangles, and those that put nothing on the screen.
    steps: u32,
    partial: u32,
    skipped: u32,
    causes: BTreeMap<String, u32>,
    /// Causes of the frame being counted, each once however often it asked.
    pending: BTreeSet<String>,
    scroll: Scroll,
}

/// One root frame drawn while the wheel was turning.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScrollFrame {
    pub presented: bool,
    pub ui_ms: f64,
    pub draw_ms: f64,
    pub present_ms: f64,
    /// 0 when unknown.
    pub refresh_hz: f32,
}

/// Fewer timed gaps than this say nothing about evenness.
const BURST_GAPS: usize = 30;

/// Frames that asked for one another: a scroll, a drag or a transition. Unlike
/// the minute's scroll counts, a gap is timed only when the frame before asked
/// for the next at once, so waiting for input is never counted as a miss.
#[derive(Debug, Default)]
pub struct Burst {
    last: Option<Instant>,
    continuing: bool,
    hz: f32,
    scroll: bool,
    unchanged: u32,
    gaps: Vec<f64>,
    work: Vec<f64>,
}

/// One root frame, for [`Burst`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BurstFrame {
    pub presented: bool,
    /// It asked for the next frame without delay.
    pub continues: bool,
    pub scrolling: bool,
    /// UI, drawing and presenting, without waiting.
    pub work_ms: f64,
    pub refresh_hz: f32,
}

impl Burst {
    /// Adds a frame; returns the line of a burst that is over.
    pub fn add(&mut self, now: Instant, frame: BurstFrame) -> Option<String> {
        let gap = self.last.map(|last| now.saturating_duration_since(last));
        let over = gap.is_some_and(|gap| gap > PAUSE);
        let line = if over { self.finish() } else { None };
        self.scroll |= frame.scrolling;
        self.hz = frame.refresh_hz;
        if !frame.presented {
            self.unchanged += u32::from(self.continuing);
            // Nothing new on screen: the next gap would span two frames.
            self.last = self.last.filter(|_| !over);
            self.continuing = false;
            return line;
        }
        if self.continuing
            && !over
            && let Some(gap) = gap
        {
            self.gaps.push(gap.as_secs_f64() * 1000.0);
            self.work.push(frame.work_ms);
        }
        self.last = Some(now);
        self.continuing = frame.continues;
        line
    }

    /// Ends the burst being counted.
    pub fn finish(&mut self) -> Option<String> {
        let mut burst = std::mem::take(self);
        if burst.gaps.len() < BURST_GAPS {
            return None;
        }
        let period = if burst.hz >= 1.0 { 1000.0 / f64::from(burst.hz) } else { 0.0 };
        let missed: u64 =
            burst
                .gaps
                .iter()
                .map(|gap| {
                    if period > 0.0 { ((gap / period).round() as u64).saturating_sub(1) } else { 0 }
                })
                .sum();
        burst.gaps.sort_by(f64::total_cmp);
        let at = |share: usize| burst.gaps[(burst.gaps.len() - 1) * share / 100];
        Some(format!(
            "burst kind={} hz={:.0} frames={} median_ms={:.1} p95_ms={:.1} p99_ms={:.1} \
             max_ms={:.1} missed={missed} unchanged={} work_p95_ms={:.1}",
            if burst.scroll { "scroll" } else { "motion" },
            burst.hz,
            burst.gaps.len() + 1,
            at(50),
            at(95),
            at(99),
            at(100),
            burst.unchanged,
            p95(&mut burst.work),
        ))
    }
}

/// Longer between two pictures than this is a pause, not missed refreshes.
const PAUSE: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct Scroll {
    frames: u32,
    presented: u32,
    last: Option<Instant>,
    /// Time and count of the gaps between pictures, pauses left out.
    between: Duration,
    gaps: u32,
    missed: u64,
    ui: Vec<f64>,
    draw: Vec<f64>,
    present: Vec<f64>,
}

impl Scroll {
    fn add(&mut self, now: Instant, frame: ScrollFrame) {
        self.frames += 1;
        self.ui.push(frame.ui_ms);
        self.draw.push(frame.draw_ms);
        self.present.push(frame.present_ms);
        if !frame.presented {
            return;
        }
        self.presented += 1;
        if let Some(last) = self.last.replace(now) {
            let gap = now.saturating_duration_since(last);
            if gap <= PAUSE {
                self.between += gap;
                self.gaps += 1;
                if frame.refresh_hz >= 1.0 {
                    let refreshes = (gap.as_secs_f64() * f64::from(frame.refresh_hz)).round();
                    self.missed += (refreshes as u64).saturating_sub(1);
                }
            }
        }
    }

    fn line(mut self) -> Option<String> {
        if self.frames == 0 {
            return None;
        }
        let fps = f64::from(self.gaps) / self.between.as_secs_f64().max(0.001);
        Some(format!(
            "scroll frames={} presented={} wasted={} presented_fps={fps:.0} missed_vblanks={} \
             p95_ms ui={:.1} draw={:.1} present={:.1}",
            self.frames,
            self.presented,
            self.frames - self.presented,
            self.missed,
            p95(&mut self.ui),
            p95(&mut self.draw),
            p95(&mut self.present),
        ))
    }
}

fn p95(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len().saturating_sub(1) * 95 / 100).copied().unwrap_or(0.0)
}

impl FrameStats {
    /// Something asked for a frame.
    pub fn cause(&mut self, file: &str, line: u32) {
        self.pending.insert(format!("{}:{line}", short(file)));
    }

    /// A window event asked for a frame.
    pub fn event(&mut self, name: &'static str) {
        self.pending.insert(format!("event:{name}"));
    }

    /// A window was presented.
    pub fn presented(&mut self) {
        self.presented += 1;
    }

    /// An animation step: whether it was presented, and only partly.
    pub fn step(&mut self, presented: bool, partial: bool) {
        self.steps += 1;
        self.partial += u32::from(partial);
        self.skipped += u32::from(!presented);
    }

    /// Records a frame drawn while scrolling.
    pub fn scroll(&mut self, now: Instant, frame: ScrollFrame) {
        self.scroll.add(now, frame);
    }

    /// Counts a root frame; once a minute returns the line to log.
    pub fn frame(&mut self, now: Instant) -> Option<String> {
        let since = *self.since.get_or_insert(now);
        self.frames += 1;
        for cause in std::mem::take(&mut self.pending) {
            *self.causes.entry(cause).or_default() += 1;
        }
        let passed = now.saturating_duration_since(since);
        if passed < REPORT_EVERY {
            return None;
        }
        let mut top: Vec<(&String, &u32)> = self.causes.iter().collect();
        top.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        let causes: Vec<String> =
            top.iter().take(6).map(|(name, count)| format!("{name}={count}")).collect();
        let mut line = format!(
            "ui frames={} presented={} seconds={} causes: {}",
            self.frames,
            self.presented,
            passed.as_secs(),
            causes.join(" ")
        );
        if self.steps > 0 {
            let _ = write!(
                line,
                " | steps={} partial={} skipped={}",
                self.steps, self.partial, self.skipped
            );
        }
        if let Some(scroll) = std::mem::take(&mut self.scroll).line() {
            line.push_str(" | ");
            line.push_str(&scroll);
        }
        *self = Self { since: Some(now), ..Self::default() };
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle(x: f32) -> Vec<ClippedPrimitive> {
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(egui::pos2(x, 0.0), egui::Color32::RED);
        mesh.add_triangle(0, 0, 0);
        let clip_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10.0, 10.0));
        vec![ClippedPrimitive { clip_rect, primitive: Primitive::Mesh(mesh) }]
    }

    #[test]
    fn only_a_changed_picture_is_worth_presenting() {
        let of = |x, size, textures| fingerprint(size, 1.0, textures, &triangle(x));
        assert_eq!(of(1.0, [8, 8], 0), of(1.0, [8, 8], 0));
        assert_ne!(of(1.0, [8, 8], 0), of(2.0, [8, 8], 0));
        assert_ne!(of(1.0, [8, 8], 0), of(1.0, [9, 8], 0));
        assert_ne!(of(1.0, [8, 8], 0), of(1.0, [8, 8], 1));
    }

    #[test]
    fn a_cause_counts_frames_and_scrolling_is_summarised() {
        let start = Instant::now();
        let mut stats = FrameStats::default();
        let picture =
            |presented| ScrollFrame { presented, refresh_hz: 100.0, ..Default::default() };
        for (ms, presented) in [(0, true), (5, false), (10, true), (40, true), (900, true)] {
            stats.cause("src/a.rs", 1);
            stats.cause("src/a.rs", 1);
            stats.scroll(start + Duration::from_millis(ms), picture(presented));
            stats.frame(start);
        }
        let line = stats.frame(start + REPORT_EVERY).expect("a line");
        assert!(line.contains("src/a.rs:1=5"), "{line}");
        let scroll = "scroll frames=5 presented=4 wasted=1 presented_fps=50 missed_vblanks=2";
        assert!(line.contains(scroll), "{line}");
    }

    #[test]
    fn a_burst_counts_only_the_gaps_it_asked_for() {
        let start = Instant::now();
        let mut burst = Burst::default();
        let at = |us: u64| start + Duration::from_micros(us);
        let frame = |continues| BurstFrame {
            presented: true,
            continues,
            refresh_hz: 100.0,
            ..Default::default()
        };
        let mut now = 0;
        for i in 0..40 {
            // One refresh missed; then a wait for the wheel, which is no miss.
            now += match i {
                10 => 20_000,
                21 => 90_000,
                _ => 10_000,
            };
            assert_eq!(burst.add(at(now), frame(i != 20)), None);
        }
        let line = burst.add(at(now + 1_000_000), frame(false)).expect("a line");
        assert!(line.contains("hz=100 frames=39 median_ms=10.0"), "{line}");
        assert!(line.contains("max_ms=20.0 missed=1 "), "{line}");
        assert_eq!(burst.finish(), None, "one frame is no burst");
    }

    #[test]
    fn a_minute_of_frames_is_one_line_without_build_paths() {
        let start = Instant::now();
        let mut stats = FrameStats::default();
        stats.cause("/home/someone/build/crates/ytm-ui/src/bar.rs", 7);
        stats.event("cursor");
        assert_eq!(stats.frame(start), None);
        stats.presented();
        let line = stats.frame(start + REPORT_EVERY).expect("a line");
        assert!(line.starts_with("ui frames=2 presented=1 seconds=60"), "{line}");
        assert!(line.contains("crates/ytm-ui/src/bar.rs:7=1"), "{line}");
        assert!(!line.contains("someone"), "{line}");
        assert_eq!(stats.frame(start + REPORT_EVERY), None, "counting starts again");
    }

    #[test]
    fn the_minute_line_counts_animation_steps() {
        let start = Instant::now();
        let mut stats = FrameStats::default();
        assert_eq!(stats.frame(start), None);
        stats.step(true, true);
        stats.step(true, false);
        stats.step(false, false);
        let line = stats.frame(start + REPORT_EVERY).expect("a minute passed");
        assert!(line.ends_with(" | steps=3 partial=1 skipped=1"), "{line}");
    }
}
