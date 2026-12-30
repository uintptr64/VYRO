//! The native shell host: eframe viewport loop, real windows-package renderers and
//! the controller wiring.
//!
//! The main window renders `ytm_ui::shell::Shell` (windows package composition root).
//! Settings, miniplayer, authorization, old-app import, integration-error, changelog and
//! updater are opened as separate immediate viewports where the platform supports
//! them. All actions are translated by [`crate::driver::AppDriver`].

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ytm_ui::shell::ShellAction;
use ytm_ui::windows::changelog::{ChangelogAction, show_changelog};
use ytm_ui::windows::dialogs::{
    AuthorizeAction, ImportAction, IntegrationErrorAction, show_authorize, show_import_dialog,
    show_integration_error,
};
use ytm_ui::windows::miniplayer::{
    MiniplayerAction, show_miniplayer, show_miniplayer_with_artwork,
};
use ytm_ui::windows::screens::{SplashAction, show_crash, show_splash};
use ytm_ui::windows::updater::show_updater;
use ytm_ui::{UiAction, ViewModel};

use crate::driver::AppDriver;
use crate::lifecycle::{WindowBackend, WindowCommand};
use crate::runtime::Runtime;
use crate::splash::{SplashState, SplashVisual};
use crate::startup::StartupTrace;

/// eframe-backed [`WindowBackend`] used by the shell for the main window.
#[derive(Default)]
pub struct EframeWindowBackend {
    ctx: Mutex<Option<egui::Context>>,
}

impl std::fmt::Debug for EframeWindowBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EframeWindowBackend")
            .field("attached", &self.ctx.lock().map(|ctx| ctx.is_some()).unwrap_or(false))
            .finish()
    }
}

impl EframeWindowBackend {
    /// Creates a backend with no context yet; the shell attaches it on creation.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches the egui context once eframe has created it.
    pub fn attach(&self, ctx: egui::Context) {
        *self.ctx.lock().unwrap_or_else(PoisonError::into_inner) = Some(ctx);
    }
}

impl WindowBackend for EframeWindowBackend {
    fn apply(&self, command: WindowCommand) {
        let ctx = self.ctx.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Some(ctx) = ctx else {
            return;
        };
        match command {
            WindowCommand::Show => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            WindowCommand::Hide => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            WindowCommand::Close => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            WindowCommand::Minimize => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            WindowCommand::ToggleMaximize => {
                let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }
            WindowCommand::SetAlwaysOnTop(on_top) => {
                let level =
                    if on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            }
            WindowCommand::Recreate => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            WindowCommand::RequestAttention(active) => {
                let attention = if active {
                    egui::UserAttentionType::Critical
                } else {
                    egui::UserAttentionType::Reset
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention));
            }
        }
    }
}

/// A dialog drawn inside the main window, never in a window of its own: a second
/// window's pass can rebuild the shared font atlas after the main text is laid
/// out. Returns whether Escape closed it. A height of 0 fits the content.
fn dialog<R>(
    ctx: &egui::Context,
    id: &str,
    [width, height]: [f32; 2],
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> (bool, R) {
    let room = ctx.viewport_rect().size() - egui::vec2(48.0, 48.0);
    let shown = egui::Modal::new(egui::Id::unique(id)).show(ctx, |ui| {
        ui.set_width(width.min(room.x));
        if height > 0.0 {
            ui.set_height(height.min(room.y));
        }
        content(ui)
    });
    let escape = shown.is_top_modal
        && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    (escape, shown.inner)
}

/// Delay before the diagnostics line is logged, so startup work has settled.
const DIAGNOSTICS_DELAY: Duration = Duration::from_secs(30);

/// The eframe application owning the runtime and the real shell.
pub struct AppShell {
    driver: AppDriver,
    trace: StartupTrace,
    first_frame_done: bool,
    frames_seen: u64,
    deferred_started: bool,
    last_window_state: Option<ytm_ui::WindowState>,
    last_bounds: Option<ytm_core::Rect>,
    last_native_decorations: Option<bool>,
    miniplayer_level: Option<bool>,
    miniplayer_created: bool,
    miniplayer_last_size: Option<(f32, f32)>,
    last_miniplayer_bounds: Option<ytm_core::Rect>,
    last_miniplayer_title: Option<String>,
    last_main_title: Option<String>,
    last_artwork_window: Option<(u32, u32, bool, bool)>,
    last_high_contrast_check: Instant,
    /// When to log the one settled memory/renderer line; `None` once logged.
    diagnostics_due: Option<Instant>,
    /// The `--diagnose` measurement, when asked for.
    diagnose: Option<crate::diagnose::Diagnose>,
    splash: SplashState,
    native_window_attached: bool,
    /// The embedded sign-in; only where a web view exists (Windows).
    sign_in: Option<crate::sign_in_screen::SignInScreen>,
    #[cfg(target_os = "windows")]
    initial_bounds_applied: bool,
    #[cfg(target_os = "windows")]
    skip_next_bounds_save: bool,
    #[cfg(target_os = "windows")]
    native_window_ready: Option<Arc<AtomicBool>>,
    open_viewports: HashMap<String, egui::ViewportId>,
    dialog_pending: bool,
}

impl AppShell {
    /// Builds the shell around a runtime and initial view model.
    pub fn new(runtime: Arc<Runtime>, mut vm: ViewModel, trace: StartupTrace) -> Self {
        // Not ready from the very first frame: real steps show while the deferred
        // start runs, and the app must not show and then be covered.
        vm.startup = Some(crate::controller::initial_startup_vm());
        let driver = AppDriver::new(runtime, vm);
        Self {
            driver,
            trace,
            diagnostics_due: Some(Instant::now() + DIAGNOSTICS_DELAY),
            diagnose: std::env::args()
                .any(|arg| arg == "--diagnose")
                .then(|| crate::diagnose::Diagnose::new(trace_start())),
            first_frame_done: false,
            frames_seen: 0,
            deferred_started: false,
            last_window_state: None,
            last_bounds: None,
            last_native_decorations: None,
            miniplayer_level: None,
            miniplayer_created: false,
            miniplayer_last_size: None,
            last_miniplayer_bounds: None,
            last_miniplayer_title: None,
            last_main_title: None,
            last_artwork_window: None,
            last_high_contrast_check: Instant::now(),
            splash: SplashState::new(),
            native_window_attached: false,
            sign_in: None,
            #[cfg(target_os = "windows")]
            initial_bounds_applied: false,
            #[cfg(target_os = "windows")]
            skip_next_bounds_save: false,
            #[cfg(target_os = "windows")]
            native_window_ready: None,
            open_viewports: HashMap::new(),
            dialog_pending: false,
        }
    }

    /// Access the headless action driver (tests and inspection).
    pub fn driver(&mut self) -> &mut AppDriver {
        &mut self.driver
    }

    fn viewport_rect(ctx: &egui::Context) -> Option<egui::Rect> {
        ctx.input(|input| {
            let viewport = input.viewport();
            viewport.inner_rect.or(viewport.outer_rect)
        })
    }

    fn viewport_bounds(ctx: &egui::Context) -> Option<ytm_core::Rect> {
        Self::viewport_rect(ctx).map(|rect| bounds_from_points(rect, ctx.pixels_per_point()))
    }

    fn miniplayer_initial_bounds(&self, ctx: &egui::Context) -> ytm_core::Rect {
        let _ = ctx;
        let state = self.driver.runtime.state();
        let monitors = monitor_work_areas();
        if state.read().miniplayer_window_bounds.is_some() {
            return state.miniplayer_bounds(&monitors);
        }
        #[cfg(target_os = "windows")]
        {
            if let Some((work, scale)) = ytm_os::active_monitor_work_area() {
                return ytm_state::bounds::first_run_bounds(
                    work,
                    scale,
                    ytm_state::bounds::WindowSpec::miniplayer(),
                );
            }
            if let Some(main) = Self::viewport_rect(ctx) {
                let width = 600.0;
                let height = 400.0;
                let x = main.min.x + (main.width() - width) / 2.0;
                let y = main.min.y + (main.height() - height) / 2.0;
                return bounds_from_points(
                    egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(width, height)),
                    ctx.pixels_per_point(),
                );
            }
        }
        let main = state.main_window_bounds(&monitors);
        let width = 600u32;
        let height = 400u32;
        let x = main.x + (main.width.saturating_sub(width) / 2) as i32;
        let y = main.y + (main.height.saturating_sub(height) / 2) as i32;
        ytm_core::Rect { x, y, width, height }
    }

    fn sync_viewport_state(&mut self, ctx: &egui::Context) {
        let decorations = self.driver.shell.native_decorations;
        if self.last_native_decorations != Some(decorations) {
            self.last_native_decorations = Some(decorations);
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(decorations));
        }
        let (maximized, focused, fullscreen) = ctx.input(|input| {
            let viewport = input.viewport();
            (viewport.maximized, viewport.focused, viewport.fullscreen)
        });
        #[cfg(target_os = "windows")]
        let skip_bounds = std::mem::take(&mut self.skip_next_bounds_save);
        #[cfg(not(target_os = "windows"))]
        let skip_bounds = false;
        if !skip_bounds
            && self.driver.runtime.lifecycle().is_visible()
            && let Some(bounds) = Self::viewport_bounds(ctx)
            && self.last_bounds != Some(bounds)
        {
            self.last_bounds = Some(bounds);
            let _ = self.driver.runtime.state().set_window_bounds(bounds);
        }
        self.driver.runtime.lifecycle().sync_window_state(maximized, focused, fullscreen);
        let window_state = self.driver.runtime.lifecycle().window_state();
        if self.last_window_state != Some(window_state) {
            self.last_window_state = Some(window_state);
            self.driver.shell.vm.apply_event(ytm_ui::UiEvent::WindowState(window_state));
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        // An explicit quit (tray Quit, restart, signal) bypasses close-to-tray.
        if self.driver.runtime.quit_requested() || !self.driver.runtime.lifecycle().window_alive() {
            return;
        }
        let bounds = Self::viewport_bounds(ctx);
        let maximized = ctx.input(|input| input.viewport().maximized);
        let decision = self.driver.runtime.lifecycle().request_close(bounds, maximized);
        if decision == crate::lifecycle::CloseDecision::HideToTray {
            self.driver.runtime.controller().on_hidden_to_tray();
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn flush_state_deadline(&self, ctx: &egui::Context) {
        if let ytm_state::FlushOutcome::Waiting { remaining_ms } =
            self.driver.runtime.state().flush_if_due()
        {
            ctx.request_repaint_after(Duration::from_millis(remaining_ms));
        }
    }

    fn render_windows(&mut self, ctx: &egui::Context) {
        self.show_window_for_new_dialog();
        self.render_miniplayer_window(ctx);
        self.render_authorize_windows(ctx);
        self.render_import_window(ctx);
        self.render_integration_error_window(ctx);
        self.render_changelog_window(ctx);
        self.render_updater_window(ctx);
        self.sync_open_viewports(ctx);
    }

    fn sync_open_viewports(&mut self, ctx: &egui::Context) {
        let mut current = HashMap::new();
        if self.driver.miniplayer_open {
            current.insert(
                "miniplayer".to_string(),
                egui::ViewportId::from_hash_of("ytm-miniplayer-window"),
            );
        }
        for (key, id) in &self.open_viewports {
            if !current.contains_key(key) {
                ctx.send_viewport_cmd_to(*id, egui::ViewportCommand::Close);
            }
        }
        self.open_viewports = current;
    }

    /// Dialogs are inside the main window, so one that appears while it is in
    /// the tray brings it back.
    fn show_window_for_new_dialog(&mut self) {
        let pending = self.driver.import_dialog.is_some()
            || self.driver.integration_error().is_some()
            || self.driver.updater_window_open
            || !self.driver.authorization_views().is_empty();
        if pending && !self.dialog_pending && !self.driver.runtime.lifecycle().is_visible() {
            self.driver.runtime.lifecycle().show_window();
        }
        self.dialog_pending = pending;
    }

    fn render_settings_modal(&mut self, ui: &mut egui::Ui) {
        if !self.driver.settings_open {
            return;
        }
        let ctx = ui.ctx().clone();
        let tokens = self.driver.shell.vm.theme.clone();
        let view = self.driver.settings_view();
        let full = ctx.viewport_rect();
        let player_h = ytm_ui::widgets::player_bar::PLAYER_BAR_HEIGHT;
        let dim = egui::Rect::from_min_max(
            full.min,
            egui::pos2(full.right(), (full.bottom() - player_h).max(full.top())),
        );
        let state = &mut self.driver.settings_state;
        let actions =
            ytm_ui::windows::settings::show_settings_modal(&ctx, &tokens, state, &view, dim);
        for action in actions {
            let close = matches!(action, ytm_ui::windows::SettingsAction::Close);
            if matches!(action, ytm_ui::windows::SettingsAction::CopyBuildInfo) {
                let text = self.driver.build_info_text(&ctx);
                ytm_log::info!("{}", self.driver.diagnostics_line(&ctx));
                ctx.copy_text(text);
            }
            self.driver.handle_settings_action(action);
            if close {
                self.driver.settings_open = false;
            }
        }
    }

    fn render_miniplayer_window(&mut self, ctx: &egui::Context) {
        if !self.driver.miniplayer_open {
            self.miniplayer_level = None;
            self.miniplayer_created = false;
            self.miniplayer_last_size = None;
            return;
        }
        let tokens = self.driver.shell.vm.theme.clone();
        // The events already applied: no copy of the queue per frame.
        let mut view = crate::driver::miniplayer_view_of(
            &self.driver.shell.vm.player.state,
            self.driver.miniplayer_pinned,
        );
        if self.driver.shell.vm.player.preparing {
            view.author = Some("Preparing Premium...".to_owned());
        }
        let pinned = self.driver.miniplayer_pinned;
        let apply_level = self.miniplayer_level != Some(pinned);
        let id = egui::ViewportId::from_hash_of("ytm-miniplayer-window");
        let title = crate::driver::window_title(&self.driver.shell.vm.player.state, true);
        let initial_bounds =
            if self.miniplayer_created { None } else { Some(self.miniplayer_initial_bounds(ctx)) };
        let mut builder = egui::ViewportBuilder::default()
            .with_inner_size([600.0, 400.0])
            .with_min_inner_size([240.0, 240.0])
            .with_decorations(false)
            .with_resizable(true)
            .with_minimize_button(false)
            .with_maximize_button(false)
            .with_window_level(if pinned {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            })
            .with_title(title.clone());
        if let Some(bounds) = initial_bounds {
            let (x, y, width, height) = stored_bounds_to_points(bounds, ctx.pixels_per_point());
            builder = builder.with_inner_size([width, height]).with_position([x, y]);
        }
        let focus = self.driver.runtime.take_miniplayer_focus_request();
        let (closed, actions, bounds, size) =
            ctx.show_viewport_immediate(id, builder, |ui, _class| {
                if apply_level {
                    let level = if pinned {
                        egui::WindowLevel::AlwaysOnTop
                    } else {
                        egui::WindowLevel::Normal
                    };
                    ui.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
                }
                if focus {
                    ui.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                let close_requested = ui.input(|input| input.viewport().close_requested());
                let ppp = ui.ctx().pixels_per_point();
                let rect = ui.input(|input| {
                    let viewport = input.viewport();
                    viewport.inner_rect.or(viewport.outer_rect)
                });
                let bounds = rect.map(|rect| bounds_from_points(rect, ppp));
                let size = rect.map(|rect| (rect.width(), rect.height()));
                let actions = self
                    .driver
                    .with_artwork(|store| show_miniplayer_with_artwork(ui, &tokens, &view, store))
                    .unwrap_or_else(|| show_miniplayer(ui, &tokens, &view));
                (close_requested, actions, bounds, size)
            });
        if apply_level {
            self.miniplayer_level = Some(pinned);
        }
        if self.last_miniplayer_title.as_deref() != Some(title.as_str()) {
            self.last_miniplayer_title = Some(title.clone());
            if self.miniplayer_created {
                ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Title(title));
            }
        }
        if let Some(bounds) = bounds
            && self.last_miniplayer_bounds != Some(bounds)
        {
            self.last_miniplayer_bounds = Some(bounds);
            let _ = self.driver.runtime.state().set_miniplayer_bounds(bounds);
        }
        let ratio = self
            .driver
            .shell
            .vm
            .player
            .state
            .track
            .as_ref()
            .and_then(|track| crate::driver::miniplayer_aspect_ratio(track.video_type));
        if let Some(size) = size {
            if !self.miniplayer_created {
                self.miniplayer_created = true;
                self.miniplayer_last_size = Some(size);
            } else if self.miniplayer_last_size != Some(size) {
                self.miniplayer_last_size = Some(size);
                if let Some(ratio) = ratio
                    && size.0 > 0.0
                    && size.1 > 0.0
                    && (size.0 / size.1 - ratio).abs() > 0.01
                {
                    let (width, height) =
                        crate::driver::lock_miniplayer_aspect(size.0, size.1, ratio);
                    ctx.send_viewport_cmd_to(
                        id,
                        egui::ViewportCommand::InnerSize(egui::Vec2::new(width, height)),
                    );
                }
            }
        }
        if closed {
            self.driver.handle_miniplayer_action(MiniplayerAction::Close);
        }
        for action in actions {
            self.driver.handle_miniplayer_action(action);
        }
    }

    fn render_authorize_windows(&mut self, ctx: &egui::Context) {
        let views = self.driver.authorization_views();
        for request in views {
            let tokens = self.driver.shell.vm.theme.clone();
            let id = format!("ytm-authorize-{}", request.request_id);
            let request_id = request.request_id.clone();
            let (closed, actions) =
                dialog(ctx, &id, [640.0, 0.0], |ui| show_authorize(ui, &tokens, &request));
            let actions = if closed { vec![AuthorizeAction::Deny] } else { actions };
            if actions.is_empty() {
                // Still open; keep tracking.
                self.driver.authorize_open.insert(request_id);
            } else {
                for action in actions {
                    self.driver.handle_authorize_action(&request_id, action);
                }
            }
        }
    }

    fn render_import_window(&mut self, ctx: &egui::Context) {
        let Some(view) = self.driver.import_dialog.clone() else {
            return;
        };
        let tokens = self.driver.shell.vm.theme.clone();
        let (closed, actions) = dialog(ctx, "ytm-import-window", [560.0, 0.0], |ui| {
            show_import_dialog(ui, &tokens, &view)
        });
        if closed {
            let action = if matches!(view.kind, ytm_ui::windows::model::ImportDialogKind::Ask) {
                ImportAction::Skip
            } else {
                ImportAction::Acknowledge
            };
            self.driver.handle_import_action(action);
        }
        for action in actions {
            self.driver.handle_import_action(action);
        }
    }

    fn render_integration_error_window(&mut self, ctx: &egui::Context) {
        let Some((name, view)) = self.driver.integration_error() else {
            return;
        };
        let tokens = self.driver.shell.vm.theme.clone();
        let (closed, actions) = dialog(ctx, "ytm-integration-error-window", [520.0, 0.0], |ui| {
            show_integration_error(ui, &tokens, &view)
        });
        if closed {
            self.driver.handle_integration_error_action(&name, IntegrationErrorAction::Acknowledge);
        }
        for action in actions {
            self.driver.handle_integration_error_action(&name, action);
        }
    }

    fn render_changelog_window(&mut self, ctx: &egui::Context) {
        if !self.driver.runtime.lifecycle().changelog_visible() {
            return;
        }
        let tokens = self.driver.shell.vm.theme.clone();
        let view = self.driver.changelog_view();
        let (closed, actions) = dialog(ctx, "ytm-changelog-window", [800.0, 600.0], |ui| {
            show_changelog(ui, &tokens, &view)
        });
        if closed {
            self.driver.handle_changelog_action(ChangelogAction::Close);
        }
        for action in actions {
            self.driver.handle_changelog_action(action);
        }
    }

    fn render_updater_window(&mut self, ctx: &egui::Context) {
        if !self.driver.updater_window_open {
            return;
        }
        let tokens = self.driver.shell.vm.theme.clone();
        let view = self.driver.updater_view();
        dialog(ctx, "ytm-updater-window", [256.0, 320.0], |ui| show_updater(ui, &tokens, &view));
    }
}

impl AppShell {
    fn render_crash_screen(&mut self, ui: &mut egui::Ui) {
        let tokens = self.driver.shell.vm.theme.clone();
        let view = self.driver.crash_view();
        let actions = show_crash(ui, &tokens, &view);
        let ctx = ui.ctx().clone();
        for action in actions {
            if matches!(
                action,
                ytm_ui::windows::screens::CrashAction::CopyAndExit
                    | ytm_ui::windows::screens::CrashAction::CopyAndContinue
            ) {
                let _ = crate::crash::copy_crash_report(&ctx, &view);
            }
            self.driver.handle_crash_action(action);
        }
    }
}

impl AppShell {
    fn sync_titles(&mut self, ctx: &egui::Context) {
        let title = crate::driver::window_title(&self.driver.shell.vm.player.state, false);
        if self.last_main_title.as_deref() != Some(title.as_str()) {
            self.last_main_title = Some(title.clone());
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn render_overlays(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let starting = matches!(
            self.driver.runtime.player_availability(),
            ytm_ui::PlayerAvailability::Starting
        );
        let status = self.driver.runtime.view_status();
        let load_error = self.driver.runtime.view_load_error();
        let visual = self.splash.update(now, status, starting, load_error.as_deref());
        let tokens = self.driver.shell.vm.theme.clone();
        let rect = ctx.viewport_rect();
        match visual {
            SplashVisual::Hidden => {}
            SplashVisual::Showing { text, slow, alpha } => {
                let actions = self.paint_splash(ctx, rect, &tokens, text, slow, None, alpha);
                for action in actions {
                    self.driver.handle_splash_action(action);
                }
                let delay = if alpha < 1.0 { 16 } else { 250 };
                ctx.request_repaint_after(Duration::from_millis(delay));
            }
            SplashVisual::Error { message, alpha } => {
                let actions =
                    self.paint_splash(ctx, rect, &tokens, "", false, Some(&message), alpha);
                for action in actions {
                    self.driver.handle_splash_action(action);
                }
            }
        }
        if self.driver.runtime.view_unresponsive() {
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("ytm-unresponsive-overlay"),
            ));
            painter.rect_filled(
                rect,
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(127, 127, 127, 128),
            );
            ctx.set_cursor_icon(egui::CursorIcon::Wait);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_splash(
        &self,
        ctx: &egui::Context,
        rect: egui::Rect,
        tokens: &ytm_ui::ThemeTokens,
        text: &str,
        slow: bool,
        error: Option<&str>,
        alpha: f32,
    ) -> Vec<SplashAction> {
        let mut actions = Vec::new();
        let interactable = error.is_some();
        egui::Area::new(egui::Id::unique("ytm-splash-overlay"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .interactable(interactable)
            .show(ctx, |ui| {
                ui.set_min_size(rect.size());
                ui.set_max_size(rect.size());
                ui.multiply_opacity(alpha.clamp(0.0, 1.0));
                actions = show_splash(ui, tokens, text, slow, error);
            });
        actions
    }

    /// Makes the Sign in button open Google's page inside this window.
    #[cfg(target_os = "windows")]
    fn install_sign_in(&mut self, hwnd: isize, ctx: &egui::Context) {
        let Some(hwnd) = std::num::NonZeroIsize::new(hwnd) else { return };
        let handle = raw_window_handle::RawWindowHandle::Win32(
            raw_window_handle::Win32WindowHandle::new(hwnd),
        );
        let data_dir = self.driver.runtime.store().paths().user_data().to_path_buf();
        // Off the window thread: a scanner can hold these files.
        let leftovers = data_dir.clone();
        let _ = std::thread::Builder::new()
            .name("ytm-signin-clean".to_string())
            .spawn(move || ytm_signin::profile::remove_leftovers(&leftovers));
        let ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        let window = ytm_signin::HostWindow { handle, wake: Arc::clone(&wake) };
        let Some(factory) = ytm_signin::webview2::WebView2Factory::new(window) else { return };
        let accept = crate::sign_in_screen::accept_for(self.driver.runtime.controller().clone());
        #[cfg_attr(not(debug_assertions), allow(unused_mut))]
        let mut flow = ytm_signin::Flow::new(Box::new(factory), accept, data_dir);
        flow.delete_in_background();
        // Debug builds: check window handling without Google.
        #[cfg(debug_assertions)]
        if std::env::var_os("YTMD_SIGNIN_TEST_PAGE").is_some() {
            flow.set_start_url(ytm_signin::webview2::TEST_PAGE.to_owned());
        }
        let (screen, starter) = crate::sign_in_screen::SignInScreen::new(flow, wake);
        self.driver.runtime.controller().set_sign_in(starter);
        self.driver.runtime.controller().set_hidden_renewal(screen.hidden_renewal());
        self.sign_in = Some(screen);
    }

    /// The sign-in screen, instead of everything else, while signing in.
    fn render_sign_in(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(screen) = self.sign_in.as_mut().filter(|screen| screen.is_active()) else {
            return false;
        };
        let minimized = ui.ctx().input(|input| input.viewport().minimized.unwrap_or(false));
        let shown = !minimized && self.driver.runtime.lifecycle().is_visible();
        let tokens = self.driver.shell.vm.theme.clone();
        let outcome = screen.show(ui, &tokens, shown);
        for url in outcome.external {
            self.driver.open_sign_in_link(&url);
        }
        self.driver.shell.sync_theme(ui.ctx());
        true
    }

    #[cfg(target_os = "windows")]
    fn attach_native_window(&mut self, handle: Option<isize>, ctx: &egui::Context) {
        if self.native_window_attached {
            return;
        }
        if let Some(hwnd) = handle {
            let window = ytm_os::NativeWindow::Win32(hwnd);
            ytm_os::set_ui_watch(|name| Box::new(crate::watchdog::ui(name)));
            let _watch = crate::watchdog::ui("attach window");
            self.driver.runtime.services().set_native_window(Some(window));
            self.native_window_attached = true;
            self.install_sign_in(hwnd, ctx);
            if let Some(ready) = &self.native_window_ready {
                ready.store(true, Ordering::Release);
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn attach_native_window(&mut self, _handle: Option<isize>, _ctx: &egui::Context) {
        let _ = self.native_window_attached;
    }

    #[cfg(target_os = "windows")]
    fn apply_saved_window_bounds(&mut self, ctx: &egui::Context) {
        if self.initial_bounds_applied {
            return;
        }
        self.initial_bounds_applied = true;
        let state = self.driver.runtime.state();
        let (has_bounds, maximized) = {
            let current = state.read();
            (current.window_bounds.is_some(), current.window_maximized)
        };
        if has_bounds {
            let bounds = state.main_window_bounds(&monitor_work_areas());
            let (x, y, width, height) = stored_bounds_to_points(bounds, ctx.pixels_per_point());
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::Vec2::new(width, height)));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::Pos2::new(x, y)));
            self.skip_next_bounds_save = true;
        } else if let Some((work, scale)) = ytm_os::active_monitor_work_area() {
            let bounds = ytm_state::bounds::first_run_bounds(
                work,
                scale,
                ytm_state::bounds::WindowSpec::main_window(),
            );
            let (x, y, width, height) = stored_bounds_to_points(bounds, ctx.pixels_per_point());
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::Vec2::new(width, height)));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::Pos2::new(x, y)));
            self.skip_next_bounds_save = true;
        }
        if maximized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }
    }
}

fn monitor_work_areas() -> Vec<ytm_state::Monitor> {
    ytm_os::monitor_work_areas().into_iter().map(ytm_state::Monitor::new).collect()
}

fn bounds_from_points_scaled(rect: egui::Rect, scale: f32) -> ytm_core::Rect {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    ytm_core::Rect {
        x: (rect.min.x * scale).round() as i32,
        y: (rect.min.y * scale).round() as i32,
        width: (rect.width() * scale).round().max(1.0) as u32,
        height: (rect.height() * scale).round().max(1.0) as u32,
    }
}

fn stored_bounds_to_points_scaled(bounds: ytm_core::Rect, scale: f32) -> (f32, f32, f32, f32) {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    (
        bounds.x as f32 / scale,
        bounds.y as f32 / scale,
        (bounds.width as f32 / scale).max(1.0),
        (bounds.height as f32 / scale).max(1.0),
    )
}

fn bounds_from_points(rect: egui::Rect, pixels_per_point: f32) -> ytm_core::Rect {
    #[cfg(target_os = "windows")]
    {
        bounds_from_points_scaled(rect, pixels_per_point)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = pixels_per_point;
        bounds_from_points_scaled(rect, 1.0)
    }
}

fn stored_bounds_to_points(bounds: ytm_core::Rect, pixels_per_point: f32) -> (f32, f32, f32, f32) {
    #[cfg(target_os = "windows")]
    {
        stored_bounds_to_points_scaled(bounds, pixels_per_point)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = pixels_per_point;
        stored_bounds_to_points_scaled(bounds, 1.0)
    }
}

/// The main window's `HWND` under eframe.
#[cfg(target_os = "windows")]
fn eframe_window(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn eframe_window(_frame: &eframe::Frame) -> Option<isize> {
    None
}

impl eframe::App for AppShell {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.driver.runtime.note_exit("loop_end");
        self.close_sign_in();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // No grey flash before the first painted frame.
        self.driver.shell.vm.theme.background.to_color32().to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.frame_ui(ui, eframe_window(frame));
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.before_frame(ctx, input);
    }
}

impl ytm_host::HostApp for AppShell {
    fn presented(&mut self) {
        let data_dir = self.driver.runtime.store().paths().user_data().to_path_buf();
        // Only removes the crash marker, so it can happen a moment later.
        let _ = std::thread::Builder::new()
            .name("ytm-first-frame".to_string())
            .spawn(move || crate::graphics::first_frame(&data_dir));
    }

    fn graphics_failed(&mut self) {
        ytm_log::warn!("Direct3D 11 keeps failing; restarting with OpenGL");
        crate::graphics::mark(self.driver.runtime.store().paths().user_data());
        self.driver.runtime.request_restart();
    }

    fn on_exit(&mut self) {
        self.driver.runtime.note_exit("loop_end");
        self.close_sign_in();
    }

    fn ui(&mut self, ui: &mut egui::Ui, window: Option<isize>) {
        ytm_ui::widgets::playing::host_animates(ui.ctx());
        self.frame_ui(ui, window);
    }

    fn partial_present(&self) -> bool {
        self.driver.runtime.store().get_bool("playback.lowPowerAnimation").unwrap_or(true)
    }

    fn animate(
        &mut self,
        callback: &egui::PaintCallback,
        time: f64,
    ) -> Option<ytm_host::Animation> {
        ytm_ui::widgets::playing::animate(callback, time)
    }

    fn raw_input(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.before_frame(ctx, input);
    }

    fn device_lost(&mut self, ctx: &egui::Context) {
        ytm_log::warn!("graphics device lost; reloading artwork");
        self.driver.release_ui_resources(ctx);
        // Makes the next frame set the artwork budget again.
        self.last_artwork_window = None;
    }

    fn frame_times(&mut self, times: ytm_host::FrameTimes) {
        if let Some(diagnose) = &mut self.diagnose {
            diagnose.frame_times(times);
        }
    }
}

impl AppShell {
    fn close_sign_in(&mut self) {
        if let Some(screen) = self.sign_in.as_mut() {
            screen.shutdown();
        }
    }

    fn before_frame(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let Some(diagnose) = &mut self.diagnose else { return };
        let driver = &self.driver;
        let done = diagnose.before_frame(input, || driver.diagnostics_line(ctx));
        let page = diagnose.take_page();
        if let Some(page) = page {
            let route = match page {
                crate::diagnose::Page::Home => ytm_ui::Route::Home,
                crate::diagnose::Page::LongList => {
                    ytm_ui::Route::Library { section: ytm_api::LibrarySection::Songs }
                }
            };
            self.driver.handle_shell_action(ShellAction::Ui(UiAction::Navigate(route)));
        }
        if done {
            self.driver.runtime.request_quit();
        }
    }

    /// One frame of the shell, whichever window host runs it.
    fn frame_ui(&mut self, ui: &mut egui::Ui, window: Option<isize>) {
        if let Some(diagnose) = &mut self.diagnose {
            diagnose.wake(ui.ctx());
        }
        #[cfg(debug_assertions)]
        ytm_ui::probe::begin_frame();
        let _watch = crate::watchdog::ui("frame");
        let ctx = ui.ctx().clone();
        // "Low-power animation" also holds the loading skeletons still.
        ytm_ui::widgets::skeleton::set_still(
            &ctx,
            self.driver.runtime.store().get_bool("playback.lowPowerAnimation").unwrap_or(true),
        );
        // An explicit quit needs one closing frame only: sending Close and
        // returning at once lets eframe drop the window before another full
        // shell render and llvmpipe paint can delay it (the quit backstop is
        // shorter than two slow startup frames).
        if self.driver.runtime.quit_requested() {
            self.driver.runtime.note_exit("frame");
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            #[cfg(debug_assertions)]
            ytm_ui::probe::end_frame();
            return;
        }
        if self.last_high_contrast_check.elapsed() >= Duration::from_secs(2) {
            self.last_high_contrast_check = Instant::now();
            self.driver.shell.vm.set_high_contrast(ytm_os::prefers_high_contrast());
        }
        self.attach_native_window(window, &ctx);
        #[cfg(target_os = "windows")]
        self.apply_saved_window_bounds(&ctx);
        let visual = {
            let rect = ctx.viewport_rect();
            let visible = self.driver.runtime.lifecycle().is_visible()
                && ctx.input(|input| {
                    input.viewport().visible().unwrap_or(true)
                        && !input.viewport().minimized.unwrap_or(false)
                });
            // Pictures are decoded in physical pixels, so the budget is too.
            let ppp = ctx.pixels_per_point();
            let side = |points: f32| (points * ppp).round().max(1.0) as u32;
            (side(rect.width()), side(rect.height()), visible, self.driver.miniplayer_open)
        };
        let now = Instant::now();
        if let Some(wait) = self.driver.offload_tick(&ctx, !visual.2, now, ytm_host::OFFLOAD_AFTER)
        {
            ctx.request_repaint_after(wait);
        }
        // Hidden for less than the delay, the window keeps the budget it had.
        let visual = (visual.0, visual.1, visual.2 || !self.driver.offloaded(), visual.3);
        if self.last_artwork_window != Some(visual) {
            self.last_artwork_window = Some(visual);
            self.driver.set_artwork_budget_for_window_state(visual.0, visual.1, !visual.2);
        }
        if self.frames_seen >= 1 && visual.2 && !self.driver.artwork_started() {
            self.driver.start_artwork_for_window(Some((visual.0, visual.1)));
            // The first frame was drawn without the pages/player-bar state; paint
            // the installed widgets on the next frame instead of waiting for input.
            ctx.request_repaint();
        }
        self.frames_seen = self.frames_seen.saturating_add(1);
        let first_frame = !self.first_frame_done;
        if first_frame {
            self.first_frame_done = true;
            self.trace.mark("first-frame");
            // Schedule the second frame so the pages/player bar installed after the
            // first frame are painted even when the app starts idle.
            ctx.request_repaint();
        }
        if self.deferred_started {
            let handled = self.driver.runtime.pump_os_requests();
            if handled > 0 {
                ctx.request_repaint();
            }
        }
        self.driver.apply_events();
        // Hidden window or not: a renewal in the unseen view goes on.
        if self.sign_in.as_mut().is_some_and(|screen| screen.tick_hidden()) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if let Some(wait) = self.driver.preparing_due() {
            ctx.request_repaint_after(wait);
        }
        if self.driver.runtime.session_end_requested() {
            // Confirmed OS session end: close immediately and never paint a dialog or
            // overlay on top of the shutdown.
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            #[cfg(debug_assertions)]
            ytm_ui::probe::end_frame();
            return;
        }
        let session_terminating = self.driver.runtime.session_terminating();
        if !first_frame {
            self.sync_viewport_state(&ctx);
        }
        self.sync_titles(&ctx);
        self.handle_close_request(&ctx);
        if self.driver.runtime.lifecycle().is_crashed() {
            if !session_terminating {
                self.render_crash_screen(ui);
            }
        } else if !self.render_sign_in(ui) {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let settings_was_open = self.driver.settings_open;
                let actions = self.driver.shell.show(ui);
                if !settings_was_open {
                    for action in actions {
                        self.driver.handle_shell_action(action);
                    }
                }
                self.driver.shell.sync_theme(&ctx);
                if !session_terminating {
                    self.render_settings_modal(ui);
                    self.render_windows(&ctx);
                }
            }));
            if let Err(payload) = outcome {
                let message = crate::crash::panic_message(payload.as_ref());
                self.driver.runtime.handle_panic(message);
                ctx.request_repaint();
            }
            if self.driver.runtime.lifecycle().is_crashed() && !session_terminating {
                self.render_crash_screen(ui);
            }
        }
        let signing_in = self.sign_in.as_ref().is_some_and(|screen| screen.is_active());
        if !self.driver.runtime.lifecycle().is_crashed() && !session_terminating && !signing_in {
            self.render_overlays(&ctx);
        }
        self.flush_state_deadline(&ctx);
        if let Some(due) = self.diagnostics_due {
            let remaining = due.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.diagnostics_due = None;
                ytm_log::info!("{}", self.driver.diagnostics_line(&ctx));
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
        #[cfg(debug_assertions)]
        ytm_ui::probe::end_frame();
        // Queue artwork after the frame is drawn so request building and worker
        // wake-ups never delay first paint or widget layout. Texture uploads
        // happen inside the draw pass, never here.
        self.driver.prefetch_artwork(&ctx);
        if !self.deferred_started && !self.driver.runtime.quit_requested() {
            self.deferred_started = true;
            self.driver.runtime.start_deferred();
        }
    }
}

/// Early process start for `--diagnose`; set by `main`.
static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Remembers when the process started. Later calls are ignored.
pub fn mark_process_start() {
    let _ = PROCESS_START.set(Instant::now());
}

fn trace_start() -> Instant {
    *PROCESS_START.get_or_init(Instant::now)
}

/// Runs the real native shell (main viewport plus separate windows).
pub fn run_shell(
    runtime: Arc<Runtime>,
    vm: ViewModel,
    window_backend: Arc<EframeWindowBackend>,
    options: eframe::NativeOptions,
    trace: StartupTrace,
) -> eframe::Result {
    eframe::run_native(
        "vyro",
        options,
        Box::new(move |cc| {
            crate::diag::record_gl_renderer();
            Ok(Box::new(create_shell(&cc.egui_ctx, runtime, vm, &window_backend, trace)))
        }),
    )
}

/// Runs the shell on our own window host with the Direct3D 11 painter.
pub fn run_shell_host(
    runtime: Arc<Runtime>,
    vm: ViewModel,
    window_backend: Arc<EframeWindowBackend>,
    viewport: egui::ViewportBuilder,
    trace: StartupTrace,
) -> Result<(), String> {
    let graphics = runtime.store().get_string(crate::graphics::SETTING);
    ytm_host::run(viewport, graphics.as_deref(), move |ctx, renderer| {
        crate::diag::set_renderer(renderer);
        create_shell(ctx, runtime, vm, &window_backend, trace)
    })
}

/// Connects the runtime to the window host and builds the shell.
fn create_shell(
    context: &egui::Context,
    runtime: Arc<Runtime>,
    vm: ViewModel,
    window_backend: &EframeWindowBackend,
    trace: StartupTrace,
) -> AppShell {
    let ctx = context.clone();
    let wake_ctx = ctx.clone();
    runtime.set_wake(Arc::new(move || wake_ctx.request_repaint()));
    window_backend.attach(ctx.clone());
    ctx.request_repaint();
    #[cfg(target_os = "windows")]
    let native_window_ready = Arc::new(AtomicBool::new(false));
    if !runtime.lifecycle().is_visible() {
        let hidden_runtime = Arc::clone(&runtime);
        #[cfg(target_os = "windows")]
        let ready = Arc::clone(&native_window_ready);
        let _ = std::thread::Builder::new().name("ytm-hidden-start".to_string()).spawn(move || {
            #[cfg(target_os = "windows")]
            {
                // Wait briefly for the first UI frame to attach the window
                // handle so Windows OS services install with it.
                let deadline = Instant::now() + Duration::from_secs(1);
                while !ready.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            #[cfg(not(target_os = "windows"))]
            std::thread::sleep(Duration::from_millis(100));
            hidden_runtime.start_deferred();
        });
    }
    #[cfg(target_os = "windows")]
    let shell = {
        let mut shell = AppShell::new(runtime, vm, trace);
        shell.native_window_ready = Some(native_window_ready);
        shell
    };
    #[cfg(not(target_os = "windows"))]
    let shell = AppShell::new(runtime, vm, trace);
    shell
}

/// Kept as a compatibility alias for tests that import the old name.
pub fn run_demo_shell(
    runtime: Arc<Runtime>,
    vm: ViewModel,
    options: eframe::NativeOptions,
    trace: StartupTrace,
) -> eframe::Result {
    let window_backend = Arc::new(EframeWindowBackend::new());
    run_shell(runtime, vm, window_backend, options, trace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_scale_round_trip_for_hidpi_physical_pixels() {
        let rect = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
        let physical = bounds_from_points_scaled(rect, 1.5);
        assert_eq!(physical, ytm_core::Rect { x: 150, y: 75, width: 1200, height: 900 });
        let (x, y, width, height) = stored_bounds_to_points_scaled(physical, 1.5);
        assert!((x - 100.0).abs() < 0.01);
        assert!((y - 50.0).abs() < 0.01);
        assert!((width - 800.0).abs() < 0.01);
        assert!((height - 600.0).abs() < 0.01);
    }

    #[test]
    fn stored_bounds_scale_ignores_invalid_scale() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(300.0, 200.0));
        let bounds = bounds_from_points_scaled(rect, 0.0);
        assert_eq!(bounds, ytm_core::Rect { x: 10, y: 20, width: 300, height: 200 });
    }
}
