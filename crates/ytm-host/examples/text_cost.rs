//! What the text mode costs: font atlas memory, the first frame of a screen
//! and a scrolled frame (egui run and tessellation, no GPU), legacy against
//! sharp. `cargo run --release -p ytm-host --example text_cost`

use std::time::Instant;

use ytm_api::testing::block_on;
use ytm_api::{Cancellation, DemoApi, MusicApi};
use ytm_ui::LoadedPage;
use ytm_ui::images::ArtworkStore;
use ytm_ui::input::UiEvent;
use ytm_ui::pages::{self, PagesState};
use ytm_ui::route::Route;
use ytm_ui::shell::{PageSlot, Shell};
use ytm_ui::theme::ThemeTokens;
use ytm_ui::view_model::ViewModel;
use ytm_ui::widgets::fonts::{TextMode, set_text_mode};
use ytm_ui::windows::{SettingsState, SettingsView, show_settings};

struct Pages(PagesState);

impl PageSlot for Pages {
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        vm: &ViewModel,
        _: &ThemeTokens,
    ) -> Vec<ytm_ui::UiAction> {
        pages::render(ui, vm, &mut self.0)
    }
}

struct NoFetch;

impl ytm_ui::images::ArtworkFetcher for NoFetch {
    fn fetch(&self, _: &str, _: usize) -> Result<Vec<u8>, ytm_ui::images::ImageError> {
        Err(ytm_ui::images::ImageError::Http("offline".into()))
    }
}

fn shell(playlist: bool) -> Shell {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let mut shell = Shell::new(ThemeTokens::dark());
    shell.set_page_slot(Box::new(Pages(PagesState::new())));
    shell.set_artwork_store(ArtworkStore::with_fetcher(std::sync::Arc::new(NoFetch), None));
    shell.vm.apply_event(UiEvent::LibrarySidebar(Box::new(ytm_ui::demo_library(40))));
    shell.vm.apply_event(UiEvent::Home(Box::new(ytm_ui::pages::home_demo::demo_home())));
    if playlist {
        let mut page = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).expect("playlist");
        let base = page.tracks.clone();
        page.tracks = (0..500)
            .map(|at| {
                let mut track = base[at % base.len()].clone();
                track.title = format!("{} {at}", track.title);
                track
            })
            .collect();
        page.track_count = 500;
        page.continuation = None;
        let route = Route::Playlist { id: "PLdemo_roadtrip".into() };
        shell.vm.navigate(route.clone());
        shell.vm.set_page(route, LoadedPage::Playlist(page));
    } else {
        let page = block_on(api.home(None, &cancel)).expect("home");
        shell
            .vm
            .apply_event(UiEvent::PageLoaded { route: Route::Home, page: LoadedPage::Home(page) });
    }
    shell
}

/// `[atlas bytes, first frame µs, scrolled frame µs (median)]`.
fn measure(screen: &str, mode: TextMode, scale: f32) -> [f64; 3] {
    set_text_mode(mode, true);
    let ctx = egui::Context::default();
    ytm_ui::widgets::fonts::install_app_fonts(&ctx);
    ytm_ui::widgets::fonts::configure_text_options(&ctx);
    ThemeTokens::dark().apply_egui(&ctx);
    ctx.set_pixels_per_point(scale);
    let mut shell = (screen != "settings").then(|| shell(screen == "playlist500"));
    let mut state = SettingsState::default();
    let view = SettingsView::default();
    let size = egui::vec2(1280.0, 800.0);
    let mut times = Vec::new();
    let mut first = 0.0;
    for step in 0..240 {
        // Down for two seconds, then back up, so rows keep coming into view.
        let delta = if step < 120 { -40.0 } else { 40.0 };
        let mut events = vec![egui::Event::PointerMoved(egui::pos2(800.0, 400.0))];
        if step > 4 {
            events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, delta),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(f64::from(step) / 60.0),
            events,
            ..Default::default()
        };
        let start = Instant::now();
        let mut out = ctx.run_ui(input, |ui| match &mut shell {
            Some(shell) => {
                let _ = shell.show(ui);
            }
            None => {
                let _ = show_settings(ui, &ThemeTokens::dark(), &mut state, &view);
            }
        });
        out.textures_delta.clear();
        let shapes = std::mem::take(&mut out.shapes);
        std::hint::black_box(ctx.tessellate(shapes, out.pixels_per_point));
        let micros = start.elapsed().as_secs_f64() * 1e6;
        if step == 0 {
            first = micros;
        } else if step > 10 {
            times.push(micros);
        }
    }
    times.sort_by(f64::total_cmp);
    let [w, h] = ctx.fonts(|fonts| fonts.font_image_resolution());
    [(w * h * 4) as f64, first, times[times.len() / 2]]
}

fn main() {
    for screen in ["home", "playlist500", "settings"] {
        for scale in [1.0, 1.5] {
            // Alternated and repeated: the machine is shared.
            let mut runs = [Vec::new(), Vec::new()];
            for _ in 0..5 {
                for (at, mode) in [TextMode::Legacy, TextMode::Sharp].into_iter().enumerate() {
                    runs[at].push(measure(screen, mode, scale));
                }
            }
            for (name, runs) in ["legacy", "sharp"].iter().zip(runs) {
                let median = |i: usize| {
                    let mut v: Vec<f64> = runs.iter().map(|r| r[i]).collect();
                    v.sort_by(f64::total_cmp);
                    v[v.len() / 2]
                };
                println!(
                    "COST {screen} {scale} {name}: atlas {:.0} KiB, first {:.1} ms, scroll {:.3} ms",
                    median(0) / 1024.0,
                    median(1) / 1000.0,
                    median(2) / 1000.0
                );
            }
        }
    }
}
