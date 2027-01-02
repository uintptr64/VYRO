//! The player bar's song area: one tooltip at most, and only for cut names;
//! the quiet line with the stream's quality.

use egui::{Context, Event, Pos2, RawInput, Rect, Shape, pos2, vec2};
use ytm_core::{PlayerState, Track, VideoState};
use ytm_ui::ThemeTokens;
use ytm_ui::view_model::ViewModel;
use ytm_ui::widgets::player_bar::{PLAYER_BAR_HEIGHT, PlayerBarState, show_player_bar};

const DETAIL: &str = "Opus · 286 kbps · 48 kHz";
const LONG: &str = "A song whose title is far too long to ever fit beside its cover in any bar";

/// Every text on screen with where it is.
fn texts(shape: &Shape, out: &mut Vec<(String, Rect)>) {
    match shape {
        Shape::Text(text) => {
            out.push((text.galley.job.text.clone(), shape.visual_bounding_rect()));
        }
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, out)),
        _ => {}
    }
}

struct App {
    ctx: Context,
    vm: ViewModel,
    bar: PlayerBarState,
    width: f32,
    time: f64,
}

impl App {
    fn new(title: &str, width: f32) -> Self {
        let ctx = Context::default();
        ytm_ui::widgets::fonts::install_app_fonts(&ctx);
        let mut vm = ViewModel::new(ThemeTokens::dark());
        vm.theme.apply_egui(&ctx);
        ctx.all_styles_mut(|style| {
            style.interaction.tooltip_delay = 0.0;
            style.interaction.show_tooltips_only_when_still = false;
        });
        let mut track = Track::placeholder("song");
        track.title = title.into();
        track.author = "Artist".into();
        track.duration_seconds = 200;
        vm.player.state = PlayerState {
            track_state: VideoState::Paused,
            track: Some(track),
            ..Default::default()
        };
        vm.player.stream_detail = Some(DETAIL.into());
        Self { ctx, vm, bar: PlayerBarState::new(), width, time: 0.0 }
    }

    fn frame(&mut self, pointer: Option<Pos2>) -> Vec<(String, Rect)> {
        self.time += 0.2;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 400.0))),
            time: Some(self.time),
            events: pointer.map(Event::PointerMoved).into_iter().collect(),
            ..Default::default()
        };
        let (vm, bar) = (&self.vm, &mut self.bar);
        let mut output = self.ctx.run_ui(input, |ui| {
            ui.add_space(400.0 - PLAYER_BAR_HEIGHT);
            ui.spacing_mut().item_spacing.y = 0.0;
            let _ = show_player_bar(ui, &vm.player, &vm.theme, bar);
        });
        output.textures_delta.clear();
        let mut out = Vec::new();
        output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut out));
        out
    }

    fn settle(&mut self) -> Vec<(String, Rect)> {
        for _ in 0..3 {
            self.frame(None);
        }
        self.frame(None)
    }

    /// Texts that appear only because the pointer rests at `at`.
    fn tooltips(&mut self, at: Pos2) -> Vec<String> {
        let before = self.settle();
        for _ in 0..4 {
            self.frame(Some(at));
        }
        let mut after: Vec<String> = self.frame(Some(at)).into_iter().map(|t| t.0).collect();
        for (text, _) in before {
            if let Some(at) = after.iter().position(|t| *t == text) {
                after.remove(at);
            }
        }
        after
    }
}

fn find<'a>(texts: &'a [(String, Rect)], needle: &str) -> Option<&'a (String, Rect)> {
    texts.iter().find(|(text, _)| text.starts_with(needle))
}

/// The middle of the title, the artist and the cover.
fn places(app: &mut App) -> [Pos2; 3] {
    let shown = app.settle();
    let title = find(&shown, &app.vm.player.state.track.as_ref().expect("track").title.clone())
        .expect("title")
        .1;
    let artist = find(&shown, "Artist").expect("artist").1;
    [
        pos2(title.left() + 20.0, title.center().y),
        pos2(artist.left() + 10.0, artist.center().y),
        pos2(title.left() - 30.0, artist.top()),
    ]
}

#[test]
fn a_cut_title_has_one_tooltip_without_the_quality() {
    for width in [360.0, 800.0, 1200.0] {
        let mut app = App::new(LONG, width);
        let [title, artist, cover] = places(&mut app);
        assert_eq!(app.tooltips(cover), ["Open album"], "{width}");
        app.frame(Some(pos2(1.0, 1.0)));
        for at in [title, artist] {
            let tips = app.tooltips(at);
            assert_eq!(tips, [format!("{LONG}\nArtist")], "{width} at {at:?}");
            app.frame(Some(pos2(1.0, 1.0)));
        }
    }
}

#[test]
fn names_that_fit_and_an_open_card_have_no_tooltip() {
    let mut app = App::new("Short", 1200.0);
    let [title, artist, _cover] = places(&mut app);
    for at in [title, artist] {
        assert_eq!(app.tooltips(at), Vec::<String>::new(), "{at:?}");
    }
    let mut app = App::new(LONG, 1200.0);
    let [title, ..] = places(&mut app);
    app.bar.card.open();
    assert_eq!(app.tooltips(title), Vec::<String>::new());
}

#[test]
fn the_quality_line_shows_only_a_settled_known_stream() {
    let mut app = App::new("Short", 1200.0);
    let shown = app.settle();
    let title = find(&shown, "Short").expect("title").1;
    let artist = find(&shown, "Artist").expect("artist").1;
    let line = find(&shown, "Opus").expect("quality").clone();
    assert!(line.0 == DETAIL || line.0 == "Opus · 286 kbps", "{line:?}");
    assert!(title.bottom() <= artist.top() + 2.0 && artist.bottom() <= line.1.top() + 2.0);
    let bar = 400.0 - PLAYER_BAR_HEIGHT;
    assert!(title.top() > bar && line.1.bottom() < 400.0, "{title:?} {line:?}");
    // Three lines centred on the cover's middle.
    let middle = (title.top() + line.1.bottom()) * 0.5;
    assert!((middle - (bar + PLAYER_BAR_HEIGHT * 0.5)).abs() < 8.0, "{middle}");

    // Unknown, or loading: nothing, and the other two stay put.
    app.vm.player.stream_detail = None;
    let unknown = app.settle();
    assert!(find(&unknown, "Opus").is_none());
    assert_eq!(find(&unknown, "Short").expect("title").1, title);
    app.vm.player.stream_detail = Some(DETAIL.into());
    app.vm.player.state.track_state = VideoState::Buffering;
    assert!(find(&app.settle(), "Opus").is_none());
}

#[test]
fn a_narrow_bar_drops_the_quality_line_first() {
    let mut last = true;
    for width in [1200.0, 760.0, 600.0, 480.0, 360.0, 240.0, 156.0] {
        let shown = App::new("Short", width).settle();
        let line = find(&shown, "Opus");
        assert!(find(&shown, "Sh").is_some(), "{width}: title gone");
        if let Some((line, _)) = line {
            assert!(!line.contains('…'), "{width}: {line}");
        }
        println!("width {width}: {:?}", line.map(|l| &l.0));
        last = line.is_some();
    }
    assert!(!last, "the smallest bar has no room for it");
}
