//! `ytm-d3d11-test`: one double-click measures the sample pages on glow and then
//! on Direct3D 11, and leaves one report and two screenshots beside the exe.
//!
//! Each renderer runs in its own child process, so a crash in one is recorded
//! and the other still runs. There is no settings, profile, single-instance,
//! registry, network, WebView2 or playhost code in this program.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "../../ytm-ui/src/pages/demo_app.rs"]
mod demo_app;
#[allow(dead_code)]
#[path = "../../ytm-app/src/diag.rs"]
mod diag;
#[path = "../../ytm-app/src/diagnose.rs"]
mod diagnose;
mod scrub;

const REPORT: &str = "ytm-diagnose-report.txt";
const RENDERERS: [&str; 2] = ["glow", "d3d11"];
const SHOT_AT: f64 = 6.0;
const LONG_LIST_AT: f64 = 7.0;
const TIMEOUT: Duration = Duration::from_secs(90);

fn main() {
    let start = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--child") => {
            let (Some(renderer), Some(dir)) = (args.get(2), args.get(3)) else {
                std::process::exit(2)
            };
            if let Err(error) = child(start, renderer, Path::new(dir)) {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        _ => {
            if let Err(error) = parent() {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
}

fn private_values(dir: &Path) -> Vec<(String, &'static str)> {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    vec![
        (dir.display().to_string(), "<folder>"),
        (env("USERPROFILE"), "<home>"),
        (env("HOME"), "<home>"),
        (env("USERNAME"), "<user>"),
        (env("USER"), "<user>"),
        (env("COMPUTERNAME"), "<computer>"),
    ]
}

fn parent() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let report = dir.join(REPORT);
    let temp = dir.join(format!("ytm-test-tmp-{}", std::process::id()));
    std::fs::create_dir_all(&temp)?;
    let mut text = String::from("ytm renderer test\n");
    save(&report, &text)?;
    for renderer in RENDERERS {
        let shot = format!("screenshot-{renderer}.png");
        let _ = std::fs::remove_file(dir.join(&shot));
        let outcome = run_child(&exe, renderer, &temp);
        let read = |name: String| std::fs::read(temp.join(name)).unwrap_or_default();
        let figures = String::from_utf8_lossy(&read(format!("{renderer}.txt"))).replace('\r', "");
        let errors = String::from_utf8_lossy(&read(format!("{renderer}.err"))).into_owned();
        let errors: Vec<&str> = errors.lines().collect();
        let tail = errors[errors.len().saturating_sub(30)..].join("\n");
        let saved = std::fs::copy(temp.join(&shot), dir.join(&shot)).is_ok();
        text.push_str(&format!(
            "\n== {renderer} ==\n{figures}result: {outcome}\nscreenshot: {}\n",
            if saved { shot.as_str() } else { "none" }
        ));
        if !tail.is_empty() {
            text.push_str(&format!("messages:\n{}\n", scrub::scrub(&tail, &private_values(&dir))));
        }
        // Written after each renderer, so nothing is lost if the next one hangs.
        save(&report, &text)?;
    }
    // A driver may hold a file for a moment after its process ends.
    for _ in 0..20 {
        if std::fs::remove_dir_all(&temp).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    text.push_str(&format!("\ntemporary folder removed: {}\ndone\n", !temp.exists()));
    save(&report, &text)
}

fn save(path: &Path, text: &str) -> std::io::Result<()> {
    if cfg!(windows) {
        std::fs::write(path, text.replace('\n', "\r\n"))
    } else {
        std::fs::write(path, text)
    }
}

fn run_child(exe: &Path, renderer: &str, temp: &Path) -> String {
    let mut command = Command::new(exe);
    command.arg("--child").arg(renderer).arg(temp).current_dir(temp).stdin(Stdio::null());
    // Anything a library or driver writes to the usual places lands in `temp`.
    for name in ["TEMP", "TMP", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
        command.env(name, temp);
    }
    match std::fs::File::create(temp.join(format!("{renderer}.err"))) {
        Ok(file) => command.stderr(file),
        Err(_) => command.stderr(Stdio::null()),
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return format!("could not start ({})", error.kind()),
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return "ok".into(),
            Ok(Some(status)) => return format!("FAILED ({status})"),
            Ok(None) if started.elapsed() < TIMEOUT => {
                std::thread::sleep(Duration::from_millis(200));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return "FAILED (stopped after 90 s)".into();
            }
        }
    }
}

struct Test {
    app: demo_app::DemoApp,
    measure: diagnose::Diagnose,
    dir: PathBuf,
    renderer: String,
    started: Option<Instant>,
    shot_asked: bool,
    long_list: bool,
    done: bool,
}

fn page(ctx: &egui::Context, name: &str) -> demo_app::DemoApp {
    let config = demo_app::DemoConfig { page: name.into(), ..Default::default() };
    demo_app::DemoApp::new(ctx, config)
}

impl Test {
    fn new(
        ctx: &egui::Context,
        start: Instant,
        renderer: &str,
        dir: &Path,
        description: &str,
    ) -> Self {
        ytm_ui::widgets::fonts::configure_text_options(ctx);
        diag::set_renderer(description.to_string());
        Self {
            app: page(ctx, "home"),
            measure: diagnose::Diagnose::new(start).report_to(dir.join(format!("{renderer}.txt"))),
            dir: dir.to_path_buf(),
            renderer: renderer.into(),
            started: None,
            shot_asked: false,
            long_list: false,
            done: false,
        }
    }

    /// Feeds the measurement its input.
    fn input(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let line = || diag::line(ctx, 0, 0, (0, 0), false);
        self.done |= self.measure.before_frame(input, line);
        // The sample pages stand in for the app's.
        match self.measure.take_page() {
            Some(diagnose::Page::Home) => self.app = page(ctx, "home"),
            Some(diagnose::Page::LongList) => self.app = page(ctx, "long"),
            None => {}
        }
    }

    /// Screenshot of the cover page, then the long list, while the measurement
    /// runs. Everything here asks for frames, so it runs inside one.
    fn frame(&mut self, ui: &mut egui::Ui) {
        self.app.draw(ui);
        let ctx = ui.ctx().clone();
        if self.done {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.measure.wake(&ctx);
        let t = self.started.get_or_insert_with(Instant::now).elapsed().as_secs_f64();
        if !self.shot_asked {
            if t >= SHOT_AT {
                self.shot_asked = true;
                let path = self.dir.join(format!("screenshot-{}.png", self.renderer));
                let save = egui::ScreenshotCallback::new(move |image| {
                    if let Err(error) = save_png(&path, &image) {
                        eprintln!("screenshot: {error}");
                    }
                });
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(save));
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(SHOT_AT - t));
            }
        }
        if !self.long_list {
            if t >= LONG_LIST_AT {
                self.long_list = true;
                self.app = page(&ctx, "long");
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(LONG_LIST_AT - t));
            }
        }
    }
}

fn save_png(path: &Path, image: &egui::ColorImage) -> Result<(), image::ImageError> {
    let bytes: Vec<u8> = image.pixels().iter().flat_map(|p| [p.r(), p.g(), p.b()]).collect();
    let [width, height] = image.resolution();
    image::save_buffer(path, &bytes, width as u32, height as u32, image::ExtendedColorType::Rgb8)
}

impl eframe::App for Test {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.input(ctx, input);
    }
}

impl ytm_host::HostApp for Test {
    fn ui(&mut self, ui: &mut egui::Ui, _window: Option<isize>) {
        self.frame(ui);
    }

    fn raw_input(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.input(ctx, input);
    }

    fn device_lost(&mut self, _ctx: &egui::Context) {
        eprintln!("the graphics device was lost and created again");
    }

    fn frame_times(&mut self, times: ytm_host::FrameTimes) {
        self.measure.frame_times(times);
    }
}

fn child(start: Instant, renderer: &str, dir: &Path) -> Result<(), String> {
    let builder = egui::ViewportBuilder::default()
        .with_title(format!("YTM renderer test ({renderer})"))
        .with_inner_size([1280.0, 800.0]);
    let (dir, name) = (dir.to_path_buf(), renderer.to_string());
    match renderer {
        "d3d11" => ytm_host::run(builder, None, move |ctx, description| {
            Test::new(ctx, start, &name, &dir, &description)
        }),
        _ => {
            let options = eframe::NativeOptions {
                viewport: builder,
                renderer: eframe::Renderer::Glow,
                persist_window: false,
                ..Default::default()
            };
            eframe::run_native(
                "ytm-renderer-test",
                options,
                Box::new(move |cc| {
                    diag::record_gl_renderer();
                    Ok(Box::new(Test::new(&cc.egui_ctx, start, &name, &dir, "renderer=glow")))
                }),
            )
            .map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nothing_that_touches_the_installed_app_is_linked() {
        let manifest = include_str!("../Cargo.toml");
        let dependencies = manifest.split("[dependencies]").nth(1).unwrap_or_default();
        for name in ["ytm-app", "ytm-store", "ytm-update"] {
            assert!(!dependencies.contains(name), "{name}");
        }
    }
}
