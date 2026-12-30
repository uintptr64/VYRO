//! How often, how evenly and at what CPU cost the host moves the playing bars.
//! Runs the real window loop; on Linux nothing is drawn or presented, so this
//! covers the scheduling and the CPU side only.
//!
//! cargo run --release -p ytm-ui --example bars_pace

use std::time::{Duration, Instant};

use egui::{Color32, Rect, Vec2, ViewportBuilder, ViewportCommand, pos2};
use ytm_ui::widgets::playing::{animate, host_animates, paint_playing, set_playing};

const SETTLE: Duration = Duration::from_secs(2);
const MEASURE: Duration = Duration::from_secs(60);

struct App {
    started: Instant,
    cpu_at_start: Option<f64>,
    ticks: Vec<Instant>,
    work: Duration,
}

/// Process CPU time (user and system) in milliseconds.
fn cpu_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = stat.rsplit(')').next().unwrap_or("");
    let ticks: f64 =
        rest.split_whitespace().skip(11).take(2).filter_map(|v| v.parse::<f64>().ok()).sum();
    // USER_HZ is 100 on Linux.
    ticks * 10.0
}

impl App {
    fn report(&self) {
        let cpu = cpu_ms() - self.cpu_at_start.unwrap_or(0.0);
        let seconds = MEASURE.as_secs_f64();
        let mut gaps: Vec<f64> =
            self.ticks.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
        gaps.sort_by(f64::total_cmp);
        let at = |q: f64| gaps.get(((gaps.len() as f64 - 1.0) * q) as usize).copied();
        let mean = gaps.iter().sum::<f64>() / gaps.len().max(1) as f64;
        let sd = (gaps.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / gaps.len().max(1) as f64)
            .sqrt();
        println!(
            "steps/s={:.1} gap_ms mean={mean:.2} sd={sd:.2} p1={:.2} p50={:.2} p99={:.2} max={:.2}",
            self.ticks.len() as f64 / seconds,
            at(0.01).unwrap_or(0.0),
            at(0.5).unwrap_or(0.0),
            at(0.99).unwrap_or(0.0),
            at(1.0).unwrap_or(0.0),
        );
        println!(
            "process cpu_ms/min={:.0} animate_us/step={:.2}",
            cpu * 60.0 / seconds,
            self.work.as_secs_f64() * 1e6 / self.ticks.len().max(1) as f64,
        );
    }
}

impl ytm_host::HostApp for App {
    fn ui(&mut self, ui: &mut egui::Ui, _window: Option<isize>) {
        host_animates(ui.ctx());
        set_playing(ui.ctx(), true);
        let rect = Rect::from_min_size(pos2(20.0, 20.0), Vec2::splat(20.0));
        paint_playing(ui.painter(), rect, Color32::WHITE);
        // The app reports playback twice a second.
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        if self.started.elapsed() >= SETTLE + MEASURE {
            self.report();
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn animate(
        &mut self,
        callback: &egui::PaintCallback,
        time: f64,
    ) -> Option<ytm_host::Animation> {
        let started = Instant::now();
        let out = animate(callback, time);
        if self.started.elapsed() >= SETTLE {
            self.cpu_at_start.get_or_insert_with(cpu_ms);
            self.ticks.push(started);
            self.work += started.elapsed();
        }
        out
    }
}

/// CPU time of one step before the graphics calls: the host's new meshes for
/// one set of bars and the comparison with the picture on screen.
fn step_cost() {
    use ytm_host::animate as host;
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        host_animates(ui.ctx());
        set_playing(ui.ctx(), true);
        let rect = Rect::from_min_size(pos2(20.0, 20.0), Vec2::splat(20.0));
        paint_playing(ui.painter(), rect, Color32::WHITE);
    });
    output.textures_delta.clear();
    let ppp = output.pixels_per_point;
    let mut kept = ctx.tessellate(output.shapes, ppp);
    let slots = host::take_slots(&kept);
    assert!(!slots.is_empty(), "no bars");
    let steps = 100_000u32;
    let started = Instant::now();
    for step in 0..steps {
        let time = f64::from(step) * ytm_ui::widgets::playing::STEP;
        host::fill(&ctx, &mut kept, &slots, ppp, |callback| animate(callback, time));
        let moved = slots.iter().map(|(at, _)| &kept[*at]);
        std::hint::black_box(ytm_host::frames::fingerprint([320, 200], ppp, 0, moved));
    }
    println!("step_cpu_us={:.2}", started.elapsed().as_secs_f64() * 1e6 / f64::from(steps));
}

fn main() {
    step_cost();
    let viewport = ViewportBuilder::default().with_inner_size([320.0, 200.0]);
    let run = ytm_host::run(viewport, None, |_, _| App {
        started: Instant::now(),
        cpu_at_start: None,
        ticks: Vec::new(),
        work: Duration::ZERO,
    });
    if let Err(error) = run {
        eprintln!("{error}");
    }
}
