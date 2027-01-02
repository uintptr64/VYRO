//! The winit event loop around egui, following what eframe does for the parts
//! the app uses. All viewports share one egui context and one painter; child
//! viewports are immediate and are drawn while the root frame runs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use egui::{ViewportBuilder, ViewportCommand, ViewportId, ViewportInfo};
use egui_winit::{ActionRequested, accesskit_winit};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::animate::{self, Age, Animation, Slots};
use crate::display::{self, Display};
use crate::frames::{Burst, BurstFrame, FrameStats, ScrollFrame, fingerprint};
use crate::occlusion::{Occlusion, PROBE_EVERY, all_covered};
use crate::offload::{HiddenTimer, Offload};
use crate::painter::{Painted, Painter, Partial};
use crate::recovery::GiveUp;
use crate::schedule::{FrameClock, Schedule, animation_pace, frame_floor, should_exit};

/// Largest texture side of Direct3D feature level 11.
const MAX_TEXTURE_SIDE: usize = 16_384;
/// Frames this soon after a wheel event count as scrolling in the log.
const SCROLLING_FOR: Duration = Duration::from_millis(300);
/// A root frame longer than this is worth a log line.
const STALL: Duration = Duration::from_millis(250);
const STALL_LOG_EVERY: Duration = Duration::from_secs(5);
/// Closest animation steps when each one redraws the whole window.
const WHOLE_STEP: Duration = Duration::from_nanos(33_333_333);

/// Wall and thread-CPU milliseconds of the parts of one root frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameTimes {
    /// Waiting for the swap chain: `(wall, cpu)`.
    pub wait: (f64, f64),
    /// Running the UI and tessellating.
    pub ui: (f64, f64),
    /// Uploading and drawing.
    pub draw: (f64, f64),
    /// Presenting.
    pub present: (f64, f64),
    /// Comparing the picture with the one on screen.
    pub hash: (f64, f64),
    /// Whether the main window got a new picture.
    pub presented: bool,
    /// Vertices of the main window's picture.
    pub vertices: usize,
    /// Texture updates (fonts and pictures) sent to the graphics card.
    pub uploads: u32,
    /// Refresh rate of the main window's display; 0 when unknown.
    pub refresh_hz: f32,
}

/// The application run by [`run`].
pub trait HostApp {
    /// Whether animation steps may draw and present only what moved.
    fn partial_present(&self) -> bool {
        true
    }
    /// The current shapes of a paint callback the UI left in the root window,
    /// so that it can move without the UI running. `time` is egui's input time.
    fn animate(&mut self, _callback: &egui::PaintCallback, _time: f64) -> Option<Animation> {
        None
    }
    /// Draws the root viewport. `window` is the main `HWND` on Windows.
    fn ui(&mut self, ui: &mut egui::Ui, window: Option<isize>);
    /// May add or change input before the frame.
    fn raw_input(&mut self, _ctx: &egui::Context, _input: &mut egui::RawInput) {}
    /// Textures other than fonts are gone and must be dropped and reloaded.
    fn device_lost(&mut self, _ctx: &egui::Context) {}
    /// The first frame reached the screen.
    fn presented(&mut self) {}
    /// Recovery keeps failing; the renderer should be given up.
    fn graphics_failed(&mut self) {}
    /// The window loop has ended; the windows still exist.
    fn on_exit(&mut self) {}
    /// Timing of a presented frame.
    fn frame_times(&mut self, _times: FrameTimes) {}
}

enum Event {
    Wake,
    AccessKit(accesskit_winit::Event),
}

impl From<accesskit_winit::Event> for Event {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

/// Client size, backbuffer, scale bits and pixels-per-point bits.
type Logged = ([u32; 2], Option<[u32; 2]>, u32, u32);

struct View<S> {
    // Declared (and so dropped) first: the swap chain goes before its window.
    surface: Option<S>,
    state: egui_winit::State,
    info: ViewportInfo,
    builder: ViewportBuilder,
    window: Arc<Window>,
    /// Shown once; before that it is painted although still invisible.
    revealed: bool,
    /// A screenshot was asked for; taken with the next frame.
    capture: Option<egui::ScreenshotCallback>,
    /// Fingerprint of the picture on screen.
    on_screen: Option<u64>,
    /// Fully covered: not drawn until a test says otherwise.
    occlusion: Occlusion,
    /// What the log last said about this window.
    logged: Option<Logged>,
    /// Which buffers hold the picture, for partial redraws.
    age: Age,
}

struct Shared<P: Painter> {
    painter: P,
    views: HashMap<ViewportId, View<P::Surface>>,
    /// Child viewports seen this frame that have no window yet.
    wanted: Vec<(ViewportId, ViewportBuilder)>,
    frees: Vec<egui::TextureId>,
    commands: Vec<(ViewportId, Vec<ViewportCommand>)>,
    lost: bool,
    /// Some frame was presented since the application was last told.
    drew: bool,
    /// Changes whenever a texture does.
    textures: u64,
    /// This frame queued a picture for the display, so vertical sync paces.
    synced: bool,
    /// Texture updates since the last root frame.
    uploads: u32,
    stats: FrameStats,
    /// The app allows steps to draw only what moved.
    allow_partial: bool,
}

fn timed<T>(out: &mut (f64, f64), work: impl FnOnce() -> T) -> T {
    let (wall, cpu) = (Instant::now(), ytm_os::diag::thread_cpu_ms());
    let value = work();
    out.0 += wall.elapsed().as_secs_f64() * 1000.0;
    out.1 += ytm_os::diag::thread_cpu_ms() - cpu;
    value
}

/// How long a window is hidden or minimised before its buffers are given back.
pub const OFFLOAD_AFTER: Duration = Duration::from_secs(15);

/// Whether the app asked to hide and close at once: a quit, whose frame must
/// not be presented.
fn is_leaving(commands: &[ViewportCommand]) -> bool {
    commands.contains(&ViewportCommand::Close)
        && commands.contains(&ViewportCommand::Visible(false))
}

fn hidden(window: &Window) -> bool {
    window.is_visible() == Some(false) || window.is_minimized() == Some(true)
}

#[cfg(target_os = "windows")]
fn hwnd(window: &Window) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn hwnd(_: &Window) -> Option<isize> {
    None
}

/// Not composed by the desktop at all, as on another virtual desktop.
#[cfg(target_os = "windows")]
fn cloaked(window: &Window) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    let Some(handle) = hwnd(window) else { return false };
    let mut value = 0u32;
    // SAFETY: a live window of this process and a writable u32 of the size given.
    let asked = unsafe {
        DwmGetWindowAttribute(
            HWND(handle as *mut _),
            DWMWA_CLOAKED,
            (&raw mut value).cast(),
            size_of::<u32>() as u32,
        )
    };
    asked.is_ok() && value != 0
}

#[cfg(not(target_os = "windows"))]
fn cloaked(_: &Window) -> bool {
    false
}

/// Uses the icon embedded in the executable (resource 1).
#[cfg(target_os = "windows")]
fn set_icon(window: &Window) {
    use winit::platform::windows::{IconExtWindows, WindowExtWindows};
    use winit::window::Icon;
    if let Ok(icon) = Icon::from_resource(1, None) {
        window.set_window_icon(Some(icon.clone()));
        window.set_taskbar_icon(Some(icon));
    }
}

#[cfg(not(target_os = "windows"))]
fn set_icon(_: &Window) {}

impl<P: Painter> Shared<P> {
    /// Creates a window, hidden until its first frame (AccessKit requires that).
    fn create(
        &mut self,
        ctx: &egui::Context,
        event_loop: &ActiveEventLoop,
        proxy: &EventLoopProxy<Event>,
        id: ViewportId,
        builder: ViewportBuilder,
    ) -> Result<(), String> {
        let window =
            egui_winit::create_window(ctx, event_loop, &builder.clone().with_visible(false))
                .map_err(|e| e.to_string())?;
        set_icon(&window);
        let window = Arc::new(window);
        let mut state = egui_winit::State::new(
            ctx.clone(),
            id,
            event_loop,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(MAX_TEXTURE_SIDE),
        );
        state.init_accesskit(event_loop, &window, proxy.clone());
        let mut info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut info, ctx, &window, true);
        // A failure here is not fatal: the recovery path retries, then uses WARP.
        let surface = match self.painter.surface(&window) {
            Ok(surface) => Some(surface),
            Err(error) => {
                ytm_os::diag::info(&format!("host: {error}"));
                self.lost = true;
                None
            }
        };
        let revealed = false;
        let (capture, on_screen) = (None, None);
        let occlusion = Occlusion::default();
        self.views.insert(
            id,
            View {
                surface,
                state,
                info,
                builder,
                window,
                revealed,
                capture,
                on_screen,
                occlusion,
                logged: None,
                age: Age::default(),
            },
        );
        Ok(())
    }

    /// Input for one viewport, with every viewport's window information.
    fn input(&mut self, ctx: &egui::Context, id: ViewportId) -> egui::RawInput {
        for view in self.views.values_mut() {
            egui_winit::update_viewport_info(&mut view.info, ctx, &view.window, false);
        }
        let infos: egui::ViewportIdMap<ViewportInfo> =
            self.views.iter().map(|(id, view)| (*id, view.info.clone())).collect();
        let mut input = match self.views.get_mut(&id) {
            Some(view) => {
                let input = view.state.take_egui_input(&view.window);
                view.info.events.clear();
                input
            }
            None => egui::RawInput::default(),
        };
        input.viewport_id = id;
        input.viewports = infos;
        input.viewports.entry(id).or_default();
        input
    }

    /// Applies platform output and textures, then keeps the frame's commands.
    fn finish(&mut self, id: ViewportId, output: &mut egui::FullOutput) {
        if let Some(view) = self.views.get_mut(&id) {
            view.state
                .handle_platform_output(&view.window, std::mem::take(&mut output.platform_output));
        }
        if !output.textures_delta.set.is_empty() {
            self.textures += 1;
        }
        for (texture, deltas) in &output.textures_delta.set {
            for delta in deltas {
                self.uploads += 1;
                self.painter.set_texture(*texture, delta);
            }
        }
        self.frees.extend(output.textures_delta.free.iter().copied());
        output.textures_delta.clear();
        for (viewport, out) in &output.viewport_output {
            if !out.commands.is_empty() {
                self.commands.push((*viewport, out.commands.clone()));
            }
        }
    }

    fn paint(
        &mut self,
        id: ViewportId,
        ppp: f32,
        zoom: f32,
        primitives: &[egui::ClippedPrimitive],
        times: &mut FrameTimes,
        // The callbacks' places, when nothing but their meshes changed, and
        // the refreshes the picture is to stay on screen.
        tick: Option<(&Slots, u32)>,
    ) {
        let Some(view) = self.views.get_mut(&id) else { return };
        if self.lost || (view.revealed && hidden(&view.window)) {
            return;
        }
        if view.surface.is_none() {
            view.on_screen = None;
            view.occlusion = Occlusion::default();
            view.age.reset();
            view.surface = self
                .painter
                .surface(&view.window)
                .inspect_err(|error| ytm_os::diag::info(&format!("host: {error}")))
                .ok();
        }
        let Some(surface) = view.surface.as_mut() else {
            self.lost = true;
            return;
        };
        // A screenshot is taken from the drawn frame, seen or not.
        if view.occlusion.covered() && view.capture.is_none() {
            return;
        }
        let size = view.window.inner_size();
        // The swap chain keeps showing the last frame: the same one again is
        // only work for the graphics card.
        let picture = timed(&mut times.hash, || {
            let client = [size.width, size.height];
            match tick {
                // Only these can have changed, and hashing all is the larger
                // part of a tick.
                Some((slots, _)) => {
                    let moved = slots.iter().filter_map(|(index, _)| primitives.get(*index));
                    fingerprint(client, ppp, self.textures, moved)
                }
                None => fingerprint(client, ppp, self.textures, primitives),
            }
        });
        // After a driver update the same picture still has to be drawn.
        let same = picture.is_some() && view.on_screen == picture && !self.painter.removed();
        if view.capture.is_none() && same {
            return;
        }
        let partial = tick
            .filter(|_| self.allow_partial && view.age.partial() && view.capture.is_none())
            .map(|(slots, _)| {
                let damage = animate::damage(primitives, slots, ppp, [size.width, size.height]);
                let changed: Vec<usize> = slots.iter().map(|(index, _)| *index).collect();
                (damage, changed)
            });
        let drawn = timed(&mut times.draw, || {
            let size = [size.width, size.height];
            let partial = partial.as_ref().map(|(damage, changed)| Partial { damage, changed });
            self.painter.draw(surface, size, ppp, primitives, partial)
        });
        if drawn == Painted::Yes
            && let Some(callback) = view.capture.take()
            && let Some(image) = self.painter.capture(surface)
        {
            callback.complete(Arc::new(image));
        }
        let shown = if drawn == Painted::Yes {
            let interval = tick.map_or(1, |(_, interval)| interval);
            timed(&mut times.present, || self.painter.present(surface, interval))
        } else {
            drawn
        };
        view.occlusion.answered(shown == Painted::Covered, view.revealed);
        // After drawing: the swap chain has followed the window by now.
        let client = [size.width, size.height];
        let backbuffer = self.painter.backbuffer(surface);
        let scale = view.window.scale_factor() as f32;
        let now = Some((client, backbuffer, scale.to_bits(), ppp.to_bits()));
        if view.logged != now {
            view.logged = now;
            let (awareness, window_dpi, monitor_dpi) = display::system(&view.window);
            Display {
                client,
                backbuffer,
                scale,
                pixels_per_point: ppp,
                zoom,
                awareness,
                window_dpi,
                monitor: view.window.current_monitor().map(|m| m.size().into()),
                monitor_dpi,
            }
            .log(id == ViewportId::ROOT);
        }
        // A frame nobody saw is sent again once the window is back.
        view.on_screen = picture.filter(|_| shown == Painted::Yes);
        match shown {
            Painted::Yes => view.age.presented(tick.is_some()),
            _ => view.age.reset(),
        }
        if shown == Painted::Yes {
            if tick.is_none() {
                self.stats.presented();
            }
            self.synced = true;
            times.presented = true;
        }
        // The device took it either way, which is what the app needs to know.
        self.drew |= shown != Painted::DeviceLost;
        self.lost |= shown == Painted::DeviceLost;
    }

    /// Asks the covered windows again; `true` when one came back.
    fn probe(&mut self) -> bool {
        let mut back = false;
        for view in self.views.values_mut() {
            if !view.occlusion.covered() {
                continue;
            }
            let occluded = view
                .surface
                .as_mut()
                .is_some_and(|surface| self.painter.test(surface) == Painted::Covered);
            view.occlusion.answered(occluded, view.revealed);
            back |= !occluded;
        }
        back
    }

    fn any_covered(&self) -> bool {
        self.views.values().any(|view| view.occlusion.covered())
    }

    fn all_covered(&self) -> bool {
        all_covered(self.views.values().map(|v| (!hidden(&v.window), v.occlusion)))
    }

    /// Sleeps until every window that presented can take another frame. A
    /// child left out would block inside its `Present` instead.
    fn wait(&mut self, times: &mut FrameTimes) {
        for view in self.views.values_mut() {
            if !hidden(&view.window)
                // Nothing presented means nothing to wait for.
                && !view.occlusion.covered()
                && let Some(surface) = view.surface.as_mut()
            {
                timed(&mut times.wait, || self.painter.wait(surface));
            }
        }
    }
}

/// Draws one immediate child viewport while the root frame is running.
fn child_frame<P: Painter>(
    shared: &Rc<RefCell<Shared<P>>>,
    ctx: &egui::Context,
    mut viewport: egui::ImmediateViewport<'_>,
) {
    let id = viewport.ids.this;
    let input = {
        let mut s = shared.borrow_mut();
        match s.views.get_mut(&id) {
            Some(view) => {
                let (changes, recreate) = view.builder.patch(viewport.builder.clone());
                if recreate {
                    s.views.remove(&id);
                    s.wanted.push((id, viewport.builder.clone()));
                } else if !changes.is_empty() {
                    s.commands.push((id, changes));
                }
            }
            None => s.wanted.push((id, viewport.builder.clone())),
        }
        s.input(ctx, id)
    };
    // No borrow is held here: the UI may open further viewports.
    let mut output = ctx.run_ui(input, |ui| (viewport.viewport_ui_cb)(ui));
    let mut s = shared.borrow_mut();
    s.finish(id, &mut output);
    if s.views.contains_key(&id) {
        let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
        let (ppp, zoom) = (output.pixels_per_point, ctx.zoom_factor());
        s.paint(id, ppp, zoom, &primitives, &mut FrameTimes::default(), None);
    }
}

/// The last root frame, kept while something in it moves.
struct Ticker {
    primitives: Vec<egui::ClippedPrimitive>,
    slots: Slots,
    pixels_per_point: f32,
    zoom: f32,
    /// egui's input time of that frame, and when it was.
    base: (f64, Instant),
    textures: u64,
    /// Client size the frame was laid out for.
    size: winit::dpi::PhysicalSize<u32>,
    at: Instant,
    /// How far apart the animation wants its steps.
    wanted: Duration,
}

type MakeApp<A> = Box<dyn FnOnce(&egui::Context, String) -> A>;

struct Host<P: Painter, A: HostApp> {
    ctx: egui::Context,
    proxy: EventLoopProxy<Event>,
    schedule: Arc<Mutex<Schedule>>,
    shared: Rc<RefCell<Shared<P>>>,
    builder: ViewportBuilder,
    make: Option<MakeApp<A>>,
    app: Option<A>,
    error: Option<String>,
    not_before: Option<Instant>,
    retry_at: Option<Instant>,
    /// Next time the covered windows are asked whether they are back.
    probe_at: Option<Instant>,
    /// The display's refresh rate and when it was read.
    refresh: Option<(Instant, f32)>,
    wheel_at: Option<Instant>,
    ticker: Option<Ticker>,
    clock: FrameClock,
    burst: Burst,
    give_up: GiveUp,
    offload: HiddenTimer,
    shown: bool,
    stall_logged: Option<Instant>,
}

impl<P: Painter + 'static, A: HostApp> Host<P, A> {
    /// Asked of the system once a second: the window may change displays.
    fn refresh_hz(&mut self, window: &Window) -> f32 {
        if self.refresh.is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(1)) {
            let millihertz = window.current_monitor().and_then(|m| m.refresh_rate_millihertz());
            self.refresh = Some((Instant::now(), millihertz.unwrap_or(0) as f32 / 1000.0));
        }
        self.refresh.map_or(0.0, |(_, hz)| hz)
    }

    /// Refreshes per picture and sleep for animation steps `wanted` apart.
    /// Where a step has to redraw the whole window they are at most 30 a second.
    fn pace(&mut self, window: &Window, wanted: Duration) -> (u32, Duration) {
        let whole = self.app.as_ref().is_some_and(|app| !app.partial_present())
            || !self.shared.borrow().painter.can_draw_partly();
        let wanted = if whole { wanted.max(WHOLE_STEP) } else { wanted };
        let hz = self.refresh_hz(window);
        let paced = self.shared.borrow().painter.paced();
        animation_pace(paced, hz, wanted)
    }

    fn repaint_now(&self) {
        self.schedule
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .request(Instant::now(), Duration::ZERO);
    }

    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let mut shared = self.shared.borrow_mut();
        shared.create(
            &self.ctx,
            event_loop,
            &self.proxy,
            ViewportId::ROOT,
            self.builder.clone(),
        )?;
        let description = shared.painter.describe();
        ytm_os::diag::info(&description);
        drop(shared);
        if let Some(make) = self.make.take() {
            self.app = Some(make(&self.ctx, description));
        }
        Ok(())
    }

    /// Rebuilds a lost device; returns whether painting can go on.
    fn restore(&mut self) -> bool {
        let mut s = self.shared.borrow_mut();
        if !s.lost {
            return true;
        }
        let now = Instant::now();
        if let Some(at) = self.retry_at
            && now < at
        {
            self.schedule.lock().unwrap_or_else(PoisonError::into_inner).request(now, at - now);
            return false;
        }
        for view in s.views.values_mut() {
            view.surface = None;
            view.occlusion = Occlusion::default();
        }
        // Waiting out a back-off is not an attempt and counts for nothing.
        if let Some(wait) = s.painter.backoff() {
            self.retry_at = Some(now + wait);
            self.schedule.lock().unwrap_or_else(PoisonError::into_inner).request(now, wait);
            return false;
        }
        if self.give_up.attempt()
            && let Some(app) = &mut self.app
        {
            app.graphics_failed();
        }
        if let Err(delay) = s.painter.recover() {
            self.retry_at = Some(Instant::now() + delay);
            self.schedule
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .request(Instant::now(), delay);
            return false;
        }
        s.lost = false;
        self.retry_at = None;
        drop(s);
        if let Some(app) = &mut self.app {
            app.device_lost(&self.ctx);
        }
        true
    }

    fn frame(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) =
            self.shared.borrow().views.get(&ViewportId::ROOT).map(|v| Arc::clone(&v.window))
        else {
            return;
        };
        let started = Instant::now();
        let mut times = FrameTimes::default();
        self.shared.borrow_mut().probe();
        // A closing window waits for no display and draws nothing more.
        let closing = self
            .shared
            .borrow()
            .views
            .get(&ViewportId::ROOT)
            .is_some_and(|v| v.info.events.contains(&egui::ViewportEvent::Close));
        if !closing {
            self.shared.borrow_mut().wait(&mut times);
        }
        // The next frame is held back from here, not from before the wait.
        let worked = Instant::now();
        self.schedule.lock().unwrap_or_else(PoisonError::into_inner).clear();
        self.restore();
        let (mut input, close_requested) = {
            let mut s = self.shared.borrow_mut();
            let close = s
                .views
                .get(&ViewportId::ROOT)
                .is_some_and(|v| v.info.events.contains(&egui::ViewportEvent::Close));
            (s.input(&self.ctx, ViewportId::ROOT), close)
        };
        let hz = self.refresh_hz(&window);
        if hz >= 1.0 {
            // egui's guess for the first frame of a motion, else 1/60 s.
            input.predicted_dt = 1.0 / hz;
            if self.shared.borrow().painter.paced() {
                input.time = input.time.map(|time| self.clock.time(time, hz));
            }
        }
        let Some(app) = &mut self.app else { return };
        app.raw_input(&self.ctx, &mut input);
        // A frame replaces whatever was moving.
        self.ticker = None;
        let clock = input.time.map(|time| (time, Instant::now()));
        let handle = hwnd(&window);
        let ctx = self.ctx.clone();
        let mut output = timed(&mut times.ui, || ctx.run_ui(input, |ui| app.ui(ui, handle)));
        let causes = ctx.repaint_causes();
        let alive: Vec<ViewportId> = output.viewport_output.keys().copied().collect();
        let continues = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .is_some_and(|root| root.repaint_delay.is_zero());
        // A hidden window is not painted: its shapes need no triangles.
        let leaving = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .is_some_and(|root| is_leaving(&root.commands));
        if leaving {
            window.set_visible(false);
        }
        // Being shown again: painted first, so it never appears blank.
        let showing = window.is_visible() == Some(false)
            && window.is_minimized() != Some(true)
            && output
                .viewport_output
                .get(&ViewportId::ROOT)
                .is_some_and(|root| root.commands.contains(&ViewportCommand::Visible(true)));
        let mut primitives = if (leaving || (hidden(&window) && !showing)) && self.shown {
            Vec::new()
        } else {
            let shapes = std::mem::take(&mut output.shapes);
            timed(&mut times.ui, || ctx.tessellate(shapes, output.pixels_per_point))
        };
        times.vertices = primitives
            .iter()
            .map(|p| match &p.primitive {
                egui::epaint::Primitive::Mesh(mesh) => mesh.vertices.len(),
                egui::epaint::Primitive::Callback(_) => 0,
                egui::epaint::Primitive::Clear(_) => 0,
            })
            .sum();
        times.refresh_hz = self.refresh_hz(&window);
        let slots = animate::take_slots(&primitives);
        let mut again = None;
        if let (Some((time, _)), Some(app)) = (clock, &mut self.app) {
            let ppp = output.pixels_per_point;
            again = animate::fill(&ctx, &mut primitives, &slots, ppp, |c| app.animate(c, time));
        }
        let pace = again.map(|wanted| self.pace(&window, wanted));
        let mut s = self.shared.borrow_mut();
        s.finish(ViewportId::ROOT, &mut output);
        times.uploads = std::mem::take(&mut s.uploads);
        if !leaving {
            let (ppp, zoom) = (output.pixels_per_point, self.ctx.zoom_factor());
            if showing && let Some(view) = s.views.get_mut(&ViewportId::ROOT) {
                view.revealed = false;
            }
            s.paint(ViewportId::ROOT, ppp, zoom, &primitives, &mut times, None);
            if showing && let Some(view) = s.views.get_mut(&ViewportId::ROOT) {
                view.revealed = true;
            }
            // A hidden, minimised or covered window asks for no animation steps.
            let animating = !hidden(&window)
                && !s.views.get(&ViewportId::ROOT).is_some_and(|view| view.occlusion.covered());
            if animating && let (Some((_, wait)), Some(base)) = (pace, clock) {
                // A picture about to be freed cannot be drawn again: the next
                // step is then a whole frame.
                let freed = primitives.iter().any(|p| {
                    matches!(&p.primitive, egui::epaint::Primitive::Mesh(m) if s.frees.contains(&m.texture_id))
                });
                if freed {
                    self.schedule
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .request(Instant::now(), wait);
                } else {
                    self.ticker = Some(Ticker {
                        primitives,
                        slots,
                        pixels_per_point: ppp,
                        zoom,
                        base,
                        textures: s.textures,
                        size: window.inner_size(),
                        at: worked + wait,
                        wanted: again.unwrap_or(WHOLE_STEP),
                    });
                }
            }
        }
        for id in std::mem::take(&mut s.frees) {
            s.painter.free_texture(id);
        }
        // Closed child viewports: drop the window and its swap chain.
        s.views.retain(|id, _| alive.contains(id));

        let commands = std::mem::take(&mut s.commands);
        let root_commands: Vec<ViewportCommand> = commands
            .iter()
            .filter(|(id, _)| *id == ViewportId::ROOT)
            .flat_map(|(_, c)| c.iter().cloned())
            .collect();
        let mut close_again = false;
        for (id, list) in commands {
            let Some(view) = s.views.get_mut(&id) else { continue };
            let mut actions = Vec::new();
            // A shown window needs a frame; a close needs one more to act on.
            close_again |= list.contains(&ViewportCommand::Close)
                || list.contains(&ViewportCommand::Visible(true));
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut view.info,
                list,
                &view.window,
                &mut actions,
            );
            for action in actions {
                let event = match action {
                    ActionRequested::Cut => Some(egui::Event::Cut),
                    ActionRequested::Copy => Some(egui::Event::Copy),
                    ActionRequested::Paste => view.state.clipboard_text().map(egui::Event::Paste),
                    ActionRequested::Screenshot(callback) => {
                        view.capture = Some(callback);
                        close_again = true;
                        None
                    }
                    ActionRequested::PaintWhileHidden => None,
                };
                view.state.egui_input_mut().events.extend(event);
            }
        }
        let wanted = std::mem::take(&mut s.wanted);
        for (id, builder) in wanted {
            if alive.contains(&id) && !s.views.contains_key(&id) {
                let visible = builder.visible.unwrap_or(true);
                match s.create(&self.ctx, event_loop, &self.proxy, id, builder) {
                    Ok(()) => {
                        if let Some(view) = s.views.get_mut(&id) {
                            view.window.set_visible(visible);
                            view.revealed = true;
                        }
                        close_again = true;
                    }
                    Err(error) => self.error = Some(error),
                }
            }
        }
        // The root window appears once it has a painted frame.
        if !self.shown {
            self.shown = true;
            if let Some(view) = s.views.get_mut(&ViewportId::ROOT) {
                view.revealed = true;
            }
            if self.builder.visible.unwrap_or(true) {
                window.set_visible(true);
                close_again = true;
            }
        }
        // Release swap chain buffers and driver memory once hidden for a while,
        // so that a quick toggle back costs nothing.
        let now_hidden = hidden(&window);
        if !now_hidden && self.offload.released() {
            ytm_os::diag::info(&format!(
                "restored: first frame ms={:.0} presented={}",
                started.elapsed().as_secs_f64() * 1000.0,
                times.presented
            ));
        }
        let step = self.offload.tick(now_hidden, Instant::now(), OFFLOAD_AFTER);
        if let Offload::Wait(left) = step {
            self.schedule
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .request(Instant::now(), left);
        } else if step == Offload::Release {
            // A visible child (the miniplayer) keeps its swap chain.
            for view in s.views.values_mut() {
                // A minimised window keeps its picture: the system restores
                // it before the app can draw, and it would appear blank.
                if hidden(&view.window) && view.window.is_minimized() != Some(true) {
                    view.surface = None;
                    view.occlusion = Occlusion::default();
                }
            }
            s.painter.trim();
            // Its picture was laid out for a swap chain that is gone.
            self.ticker = None;
        }
        let paced = s.painter.paced() && !now_hidden;
        let covered = s.all_covered();
        let lost = s.lost;
        let synced = std::mem::take(&mut s.synced);
        let drew = std::mem::take(&mut s.drew);
        drop(s);
        if drew
            && self.give_up.presented()
            && let Some(app) = &mut self.app
        {
            app.presented();
        }
        self.not_before = Some(worked + frame_floor(covered, paced, synced, times.refresh_hz));
        // A new window, a first show or a close command needs one more frame.
        // While backing off, `restore` has already scheduled the retry.
        if close_again || (lost && self.retry_at.is_none()) {
            self.repaint_now();
        }
        let line = {
            let mut s = self.shared.borrow_mut();
            for cause in &causes {
                s.stats.cause(cause.file, cause.line);
            }
            if self.wheel_at.is_some_and(|at| at.elapsed() < SCROLLING_FOR) {
                let frame = ScrollFrame {
                    presented: times.presented,
                    ui_ms: times.ui.0,
                    draw_ms: times.draw.0,
                    present_ms: times.present.0,
                    refresh_hz: times.refresh_hz,
                };
                s.stats.scroll(Instant::now(), frame);
            }
            s.stats.frame(started)
        };
        if let Some(line) = line {
            ytm_os::diag::info(&line);
        }
        let took = started.elapsed();
        if took > STALL && self.stall_logged.is_none_or(|at| at.elapsed() > STALL_LOG_EVERY) {
            self.stall_logged = Some(Instant::now());
            ytm_os::diag::info(&format!(
                "ui stall op=frame ms={} wait={:.0} ui={:.0} draw={:.0} present={:.0}",
                took.as_millis(),
                times.wait.0,
                times.ui.0,
                times.draw.0,
                times.present.0
            ));
        }
        let burst = self.burst.add(
            started,
            BurstFrame {
                presented: times.presented,
                continues,
                scrolling: self.wheel_at.is_some_and(|at| at.elapsed() < SCROLLING_FOR),
                work_ms: times.ui.0 + times.draw.0 + times.present.0,
                refresh_hz: times.refresh_hz,
            },
        );
        if let Some(line) = burst {
            ytm_os::diag::info(&line);
        }
        if let Some(app) = &mut self.app {
            app.frame_times(times);
        }
        if should_exit(close_requested, &root_commands) {
            // Gone at once: what the app still has to save takes place unseen.
            for view in self.shared.borrow().views.values() {
                view.window.set_visible(false);
            }
            event_loop.exit();
        }
    }
}

impl<P: Painter + 'static, A: HostApp> Host<P, A> {
    /// Moves the animations of the last frame, without running the UI.
    fn tick(&mut self) {
        let Some(mut ticker) = self.ticker.take() else { return };
        let Some(window) =
            self.shared.borrow().views.get(&ViewportId::ROOT).map(|v| Arc::clone(&v.window))
        else {
            return;
        };
        let (interval, sleep) = self.pace(&window, ticker.wanted);
        let Some(app) = &mut self.app else { return };
        let mut s = self.shared.borrow_mut();
        let Some(view) = s.views.get(&ViewportId::ROOT) else { return };
        // Whoever brings the window back asks for a frame.
        if hidden(&view.window) || view.occlusion.covered() || cloaked(&view.window) {
            return;
        }
        if s.lost || s.textures != ticker.textures || view.window.inner_size() != ticker.size {
            drop(s);
            self.repaint_now();
            return;
        }
        let mut times = FrameTimes::default();
        s.wait(&mut times);
        // Lined up with the display by the wait; the timer alone would drift by
        // however late it woke.
        let from = if s.painter.paced() { Instant::now() } else { ticker.at };
        let time = ticker.base.0 + ticker.base.1.elapsed().as_secs_f64();
        let ppp = ticker.pixels_per_point;
        let again =
            animate::fill(&self.ctx, &mut ticker.primitives, &ticker.slots, ppp, |callback| {
                app.animate(callback, time)
            });
        let Ticker { primitives, slots, zoom, .. } = &ticker;
        s.allow_partial = app.partial_present();
        s.paint(ViewportId::ROOT, ppp, *zoom, primitives, &mut times, Some((slots, interval)));
        let s_ref = &mut *s;
        let partial = times.presented
            && s_ref
                .views
                .get(&ViewportId::ROOT)
                .and_then(|view| view.surface.as_ref())
                .is_some_and(|surface| s_ref.painter.partial(surface));
        s_ref.stats.step(times.presented, partial);
        s.synced = false;
        s.drew = false;
        let lost = s.lost;
        drop(s);
        if lost {
            self.repaint_now();
        } else if let Some(wanted) = again {
            ticker.wanted = wanted;
            ticker.at = (from + sleep).max(Instant::now());
            self.ticker = Some(ticker);
        }
    }
}

impl<P: Painter + 'static, A: HostApp> ApplicationHandler<Event> for Host<P, A> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shared.borrow().views.is_empty() {
            match self.start(event_loop) {
                Ok(()) => self.frame(event_loop),
                Err(error) => {
                    self.error = Some(error);
                    event_loop.exit();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::RedrawRequested) {
            // Children are painted by the root frame.
            let root = self.shared.borrow().views.get(&ViewportId::ROOT).map(|v| v.window.id());
            if root == Some(window) {
                self.frame(event_loop);
            } else {
                self.repaint_now();
            }
            return;
        }
        let mut s = self.shared.borrow_mut();
        let Some((id, view)) = s.views.iter_mut().find(|(_, v)| v.window.id() == window) else {
            return;
        };
        if matches!(event, WindowEvent::MouseWheel { .. }) {
            self.wheel_at = Some(Instant::now());
        }
        let response = view.state.on_window_event(&view.window, &event);
        let mut repaint = response.repaint;
        let name = match &event {
            WindowEvent::CursorMoved { .. } => "pointer",
            WindowEvent::Resized(_) => "resize",
            WindowEvent::Focused(_) => "focus",
            WindowEvent::Occluded(_) => "occluded",
            _ => "input",
        };
        match event {
            WindowEvent::CloseRequested => {
                view.info.events.push(egui::ViewportEvent::Close);
                repaint = true;
            }
            // Ask at once so the content follows inside Windows' modal resize loop.
            WindowEvent::Resized(_) => {
                view.window.request_redraw();
                repaint = true;
            }
            WindowEvent::Moved(_)
            | WindowEvent::Focused(_)
            | WindowEvent::Occluded(_)
            | WindowEvent::ScaleFactorChanged { .. } => repaint = true,
            _ => {}
        }
        let _ = id;
        if repaint {
            s.stats.event(name);
        }
        // Not for pointer moves: a visible miniplayer beside a covered window
        // would then run a frame for each of them.
        if repaint && s.any_covered() && name != "pointer" {
            self.not_before = None;
        }
        drop(s);
        if repaint {
            self.repaint_now();
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Event) {
        let Event::AccessKit(event) = event else { return };
        let mut s = self.shared.borrow_mut();
        let Some(view) = s.views.values_mut().find(|v| v.window.id() == event.window_id) else {
            return;
        };
        match event.window_event {
            accesskit_winit::WindowEvent::InitialTreeRequested => self.ctx.enable_accesskit(),
            accesskit_winit::WindowEvent::ActionRequested(request) => {
                view.state.on_accesskit_action_request(request);
            }
            accesskit_winit::WindowEvent::AccessibilityDeactivated => self.ctx.disable_accesskit(),
        }
        drop(s);
        self.repaint_now();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Nothing announces that a covered window is visible again: ask now and
        // then, without running the UI.
        let mut probe_at = None;
        {
            let mut s = self.shared.borrow_mut();
            let now = Instant::now();
            if s.any_covered() {
                let due = self.probe_at.is_none_or(|at| now >= at);
                if due && s.probe() {
                    self.not_before = None;
                    self.schedule
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .request(now, Duration::ZERO);
                }
                if due {
                    self.probe_at = Some(now + PROBE_EVERY);
                }
                probe_at = s.any_covered().then_some(self.probe_at).flatten();
            }
            if probe_at.is_none() {
                self.probe_at = None;
            }
        }
        let deadline =
            self.schedule.lock().unwrap_or_else(PoisonError::into_inner).deadline(self.not_before);
        // A frame that is due does the animations' work as well.
        let now = Instant::now();
        if deadline.is_none_or(|at| at > now) && self.ticker.as_ref().is_some_and(|t| t.at <= now) {
            self.tick();
        }
        // Again: the tick may have asked for a frame.
        let deadline =
            self.schedule.lock().unwrap_or_else(PoisonError::into_inner).deadline(self.not_before);
        let tick_at = self.ticker.as_ref().map(|t| t.at);
        let wake = |deadline: Option<Instant>| match [deadline, probe_at, tick_at]
            .into_iter()
            .flatten()
            .min()
        {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        };
        let Some(deadline) = deadline else {
            event_loop.set_control_flow(wake(None));
            return;
        };
        if deadline > Instant::now() {
            event_loop.set_control_flow(wake(Some(deadline)));
            return;
        }
        let window =
            self.shared.borrow().views.get(&ViewportId::ROOT).map(|v| Arc::clone(&v.window));
        event_loop.set_control_flow(wake(None));
        let covered = self.shared.borrow().all_covered();
        match window {
            // A hidden window gets no redraw events, but the app still has to run
            // (tray "Show", OS requests, quit).
            // A covered one is treated alike, in case no redraw comes.
            Some(window) if covered || hidden(&window) => {
                self.frame(event_loop);
                let next = self
                    .schedule
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .deadline(self.not_before);
                if next.is_some() {
                    event_loop.set_control_flow(wake(next));
                }
            }
            Some(window) => window.request_redraw(),
            None => {}
        }
    }
}

fn run_with<P: Painter + 'static, A: HostApp>(
    painter: P,
    builder: ViewportBuilder,
    make: MakeApp<A>,
) -> Result<(), String> {
    let event_loop = EventLoop::<Event>::with_user_event().build().map_err(|e| e.to_string())?;
    let ctx = egui::Context::default();
    ctx.set_embed_viewports(false);
    let schedule = Arc::new(Mutex::new(Schedule::default()));
    {
        let schedule = Arc::clone(&schedule);
        let proxy = Mutex::new(event_loop.create_proxy());
        ctx.set_request_repaint_callback(move |info| {
            schedule
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .request(Instant::now(), info.delay);
            let _ = proxy.lock().unwrap_or_else(PoisonError::into_inner).send_event(Event::Wake);
        });
    }
    let shared = Rc::new(RefCell::new(Shared {
        painter,
        views: HashMap::new(),
        wanted: Vec::new(),
        frees: Vec::new(),
        commands: Vec::new(),
        lost: false,
        drew: false,
        textures: 0,
        synced: false,
        uploads: 0,
        stats: FrameStats::default(),
        allow_partial: true,
    }));
    {
        let shared = Rc::downgrade(&shared);
        egui::Context::set_immediate_viewport_renderer(move |ctx, viewport| {
            if let Some(shared) = shared.upgrade() {
                child_frame(&shared, ctx, viewport);
            }
        });
    }
    let mut host = Host {
        ctx,
        proxy: event_loop.create_proxy(),
        schedule,
        shared,
        builder,
        make: Some(make),
        app: None,
        error: None,
        not_before: None,
        retry_at: None,
        probe_at: None,
        refresh: None,
        wheel_at: None,
        ticker: None,
        clock: FrameClock::default(),
        burst: Burst::default(),
        give_up: GiveUp::default(),
        offload: HiddenTimer::default(),
        shown: false,
        stall_logged: None,
    };
    event_loop.run_app(&mut host).map_err(|e| e.to_string())?;
    // A burst still open at quit.
    if let Some(line) = host.burst.finish() {
        ytm_os::diag::info(&line);
    }
    if let Some(app) = &mut host.app {
        app.on_exit();
    }
    host.error.map_or(Ok(()), Err)
}

/// Runs `make`'s app until its root window closes. `make` receives the egui
/// context and a `renderer=…` description.
pub fn run<A: HostApp>(
    builder: ViewportBuilder,
    // The "Graphics mode" setting; see [`crate::mode`].
    graphics: Option<&str>,
    make: impl FnOnce(&egui::Context, String) -> A + 'static,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let painter = crate::d3d11::D3d11::new(graphics)?;
    #[cfg(not(target_os = "windows"))]
    let painter = {
        let _ = graphics;
        crate::painter::NullPainter
    };
    run_with(painter, builder, Box::new(make))
}

#[cfg(test)]
mod leaving_tests {
    use super::*;

    #[test]
    fn only_hide_and_close_together_skip_the_last_frame() {
        assert!(is_leaving(&[ViewportCommand::Visible(false), ViewportCommand::Close]));
        assert!(!is_leaving(&[ViewportCommand::Close]));
        assert!(!is_leaving(&[ViewportCommand::Visible(false)]));
    }
}
