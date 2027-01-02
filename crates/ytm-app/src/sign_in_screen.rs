//! The screen around the embedded sign-in page: our title bar, the real host
//! name, Cancel. While it is up nothing else of the app is painted or gets
//! input; the page is a native child window inside [`page_area`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use egui::{Align, Layout, Sense};
use ytm_core::CoreError;
use ytm_signin::{Accept, Answer, Bounds, Flow, HostEvent, RUNTIME_DOWNLOAD_URL, Renewed, Stage};
use ytm_ui::ThemeTokens;

use crate::controller::{Controller, SIGN_IN_TIMEOUT};
use crate::sign_in::{SignIn, SignInError};
use crate::sign_in_start::{HiddenAnswer, HiddenRenewal, SignInStarter};

/// Longest wait for an answer: the check plus writing the secret store.
const ANSWER_WAIT: Duration = SIGN_IN_TIMEOUT.saturating_add(Duration::from_secs(15));

/// The view's way into [`Controller::submit_sign_in`].
pub fn accept_for(controller: Controller) -> Accept {
    Arc::new(move |export, cancelled| {
        let sign_in =
            SignIn::from_page_export(export.cookie_header, true, export.auth_user, export.page_id);
        let answer = sign_in.and_then(|sign_in| {
            let reply = controller.submit_sign_in(sign_in);
            let deadline = Instant::now() + ANSWER_WAIT;
            let mut told = false;
            loop {
                if let Ok(answer) = reply.recv_timeout(Duration::from_millis(100)) {
                    return answer;
                }
                let late = Instant::now() >= deadline;
                if (late || cancelled.load(Ordering::Acquire)) && !told {
                    told = true;
                    controller.cancel_sign_in();
                }
                if late {
                    return Err(SignInError::TimedOut);
                }
            }
        });
        match answer {
            Ok(()) if controller.has_session_vault() => Answer::Stored,
            Ok(()) => Answer::NotStored(SignInError::NotStored.to_string()),
            Err(error @ SignInError::NotStored) => Answer::NotStored(error.to_string()),
            Err(error) => Answer::Refused(error.to_string()),
        }
    })
}

/// The Sign in button's side: only raises a flag for the UI thread.
struct Request {
    wanted: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl SignInStarter for Request {
    fn start_sign_in(&self) -> Result<(), CoreError> {
        self.wanted.store(true, Ordering::Release);
        (self.wake)();
        Ok(())
    }
}

/// Longer than the hidden view's own limit: the UI thread may be slow to
/// start it.
const HIDDEN_ANSWER_WAIT: Duration = Duration::from_secs(45);

type Waiting = Arc<Mutex<Option<Sender<Renewed>>>>;

/// The controller's side of a hidden renewal: asks the UI thread and waits.
struct HiddenRequest {
    waiting: Waiting,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl HiddenRenewal for HiddenRequest {
    fn renew(&self) -> HiddenAnswer {
        let (done, answer) = channel();
        *self.waiting.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
        (self.wake)();
        match answer.recv_timeout(HIDDEN_ANSWER_WAIT) {
            Ok(Renewed::Cookies(export)) => HiddenAnswer::Cookies(export.cookie_header),
            Ok(Renewed::NeedsUser) => HiddenAnswer::NeedsUser,
            Ok(Renewed::NoProfile) => HiddenAnswer::NoProfile,
            Ok(Renewed::Unavailable) | Err(_) => HiddenAnswer::Unavailable,
        }
    }
}

/// The bar above Google's page: two rows of buttons with room below the second.
const BAR_HEIGHT: f32 = 92.0;

/// Owns the flow on the UI thread.
pub struct SignInScreen {
    flow: Flow,
    wanted: Arc<AtomicBool>,
    renewal: Waiting,
    wake: Arc<dyn Fn() + Send + Sync>,
}

/// What the app must do after painting.
#[derive(Default)]
pub struct Outcome {
    /// Links for the default browser.
    pub external: Vec<String>,
    /// The sign-in succeeded and the view is gone.
    pub signed_in: bool,
}

/// Physical pixels of `rect`.
pub fn page_area(rect: egui::Rect, pixels_per_point: f32) -> Bounds {
    let px = |v: f32| (v * pixels_per_point).round() as i32;
    Bounds {
        x: px(rect.left()),
        y: px(rect.top()),
        width: px(rect.width()).max(0),
        height: px(rect.height()).max(0),
    }
}

impl SignInScreen {
    /// The screen, and the starter to give the controller.
    pub fn new(flow: Flow, wake: Arc<dyn Fn() + Send + Sync>) -> (Self, Arc<dyn SignInStarter>) {
        let wanted = Arc::new(AtomicBool::new(false));
        let request = Arc::new(Request { wanted: Arc::clone(&wanted), wake: Arc::clone(&wake) });
        (Self { flow, wanted, renewal: Arc::default(), wake }, request)
    }

    /// Give this to the controller.
    pub fn hidden_renewal(&self) -> Arc<dyn HiddenRenewal> {
        Arc::new(HiddenRequest { waiting: Arc::clone(&self.renewal), wake: Arc::clone(&self.wake) })
    }

    /// Runs a hidden renewal. Call every frame, shown or not; `true` while
    /// more frames are needed.
    pub fn tick_hidden(&mut self) -> bool {
        let wanted = self.renewal.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(done) = wanted {
            self.flow.renew_hidden(done);
        }
        if !self.flow.is_active() && self.flow.is_renewing() {
            self.flow.tick(Instant::now());
        }
        if let Some(report) = self.flow.take_hidden_report() {
            let peak = report
                .peak_bytes
                .map_or_else(|| "?".to_owned(), |bytes| (bytes / (1024 * 1024)).to_string());
            ytm_log::info!(
                "hidden renewal view: {}, lived {} ms, peak {peak} MB private, processes {}",
                report.outcome,
                report.lifetime.as_millis(),
                if report.processes_ended { "ended" } else { "still running" }
            );
        }
        self.flow.is_renewing()
    }

    /// Whether this screen replaces the app.
    pub fn is_active(&self) -> bool {
        self.flow.is_active() || self.wanted.load(Ordering::Acquire)
    }

    /// Quitting during sign-in: close, wait (bounded), delete the profile.
    pub fn shutdown(&mut self) {
        // Whoever waits for a renewal not yet started is let go.
        self.renewal.lock().unwrap_or_else(PoisonError::into_inner).take();
        self.flow.host_event(HostEvent::Close);
    }

    /// Paints the screen and advances the flow. `shown` is false while the
    /// window is minimised or in the tray.
    pub fn show(&mut self, ui: &mut egui::Ui, tokens: &ThemeTokens, shown: bool) -> Outcome {
        let ctx = ui.ctx().clone();
        let starting = self.wanted.swap(false, Ordering::AcqRel);
        let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, tokens.background.to_color32());
        ui.painter().rect_filled(
            egui::Rect::from_min_size(full.min, egui::vec2(full.width(), BAR_HEIGHT)),
            0.0,
            tokens.surface.to_color32(),
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            ui.add_space(10.0);
            ui.label(egui::RichText::new("Sign in to Google").color(tokens.text.to_color32()));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(10.0);
                if ui.button("Close").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button(if maximized { "Restore" } else { "Maximize" }).clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if ui.button("Minimize").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                let drag = ui.allocate_response(ui.available_size(), Sense::click_and_drag());
                if drag.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if drag.double_clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
            });
        });
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            ui.add_space(10.0);
            let leave = if *self.flow.stage() == Stage::NotStored { "Continue" } else { "Cancel" };
            if ui.button(leave).clicked() {
                self.flow.cancel();
            }
            let host = self.flow.host();
            if !host.is_empty() {
                ui.label(egui::RichText::new(host).strong().color(tokens.text.to_color32()));
            }
            match self.flow.stage() {
                Stage::Browsing => {
                    if ui.button("Go to page").clicked() {
                        self.flow.host_event(HostEvent::Focus);
                    }
                }
                Stage::Unconfirmed | Stage::NotStored | Stage::Failed | Stage::RuntimeMissing => {
                    if ui.button("Try again").clicked() {
                        self.flow.retry();
                    }
                }
                _ => {}
            }
        });
        let problem = self.flow.problem().to_owned();
        let message = match self.flow.stage() {
            Stage::Creating => "Opening Google's sign-in page…",
            Stage::Confirming => "Checking your account…",
            Stage::Closing => "Closing…",
            Stage::Unconfirmed | Stage::NotStored => problem.as_str(),
            Stage::Failed => {
                "The sign-in page couldn't be shown. Try again. If it keeps failing, install Microsoft's WebView2 Runtime again."
            }
            Stage::RuntimeMissing => {
                "Signing in needs Microsoft's WebView2 Runtime, which isn't installed. Install it, then try again."
            }
            Stage::Idle | Stage::Browsing => "",
        };
        let mut outcome = Outcome::default();
        // Inset so the window's resize edges stay ours.
        let mut area = ui.available_rect_before_wrap();
        area.min.y = area.min.y.max(full.top() + BAR_HEIGHT);
        let area = area.shrink(6.0);
        if !message.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(egui::RichText::new(message).color(tokens.text.to_color32()));
                if matches!(self.flow.stage(), Stage::RuntimeMissing | Stage::Failed)
                    && ui.button("Download from Microsoft").clicked()
                {
                    outcome.external.push(RUNTIME_DOWNLOAD_URL.to_owned());
                }
            });
        }
        if !maximized {
            ytm_ui::shell::resize_edges(ui);
        }
        let bounds = page_area(area, ctx.pixels_per_point());
        if starting {
            self.flow.start(bounds);
        }
        self.flow.host_event(HostEvent::Layout { content: bounds, scale: ctx.pixels_per_point() });
        self.flow.host_event(HostEvent::Shown(shown));
        self.flow.tick(Instant::now());
        outcome.external.append(&mut self.flow.take_external());
        outcome.signed_in = self.flow.take_signed_in();
        if self.flow.is_active() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else {
            ctx.request_repaint();
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ytm_signin::fake::Fake;

    use super::*;

    #[test]
    fn the_button_opens_a_view_below_the_bar_and_nothing_before_it() {
        let dir = std::env::temp_dir().join(format!("ytm-screen-{}", std::process::id()));
        let fake = Fake::default();
        let flow = Flow::new(Box::new(fake.clone()), Arc::new(|_, _| Answer::Stored), dir.clone());
        let (mut screen, starter) = SignInScreen::new(flow, Arc::new(|| {}));
        assert!(!screen.is_active() && fake.with(|s| s.profiles.is_empty()));
        starter.start_sign_in().unwrap();
        assert!(screen.is_active());

        let ctx = egui::Context::default();
        let tokens = ThemeTokens::dark();
        let mut frame = |width: f32, scale: f32| {
            ctx.set_pixels_per_point(scale);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 700.0),
                )),
                ..Default::default()
            };
            for _ in 0..2 {
                let mut output = ctx.run_ui(input.clone(), |ui| {
                    let _ = screen.show(ui, &tokens, true);
                });
                output.textures_delta.clear();
            }
            fake.with(|s| s.bounds)
        };
        let small = frame(800.0, 1.0);
        assert!(small.y >= 76 && small.x > 0 && small.width < 800, "{small:?}");
        let scaled = frame(800.0, 2.0);
        assert!(scaled.y >= 152 && scaled.width > small.width, "{scaled:?}");
        screen.shutdown();
        assert!(!screen.is_active());
        let _ = std::fs::remove_dir_all(dir);
    }
}
