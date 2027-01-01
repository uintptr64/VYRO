//! A skeleton has the shape of the page that replaces it: its headers and rows
//! sit where the real words will.

use egui::{Context, Pos2, RawInput, Rect, Shape, vec2};
use ytm_api::testing::block_on;
use ytm_api::{Cancellation, DemoApi, LibrarySection, MusicApi};
use ytm_ui::pages::{self, PagesState};
use ytm_ui::{LoadedPage, Route, ThemeTokens, UiEvent, ViewModel};

#[derive(Default)]
struct Painted {
    blocks: Vec<Rect>,
    texts: Vec<(String, Rect)>,
}

fn collect(shape: &Shape, block: egui::Color32, out: &mut Painted) {
    match shape {
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, block, out)),
        Shape::Rect(rect) if rect.fill == block => out.blocks.push(rect.rect),
        Shape::Text(text) => {
            let rect = text.galley.rect.translate(text.pos.to_vec2());
            out.texts.push((text.galley.text().to_owned(), rect));
        }
        _ => {}
    }
}

fn paint(route: &Route, page: Option<LoadedPage>) -> Painted {
    let tokens = ThemeTokens::dark();
    let block =
        tokens.surface_alt.to_color32().lerp_to_gamma(tokens.surface_raised.to_color32(), 0.5);
    let mut vm = ViewModel::new(tokens);
    let api = DemoApi::new();
    let account = block_on(api.account(&Cancellation::new())).expect("account");
    vm.apply_event(UiEvent::Account(account));
    vm.navigate(route.clone());
    if let Some(page) = page {
        vm.set_page(route.clone(), page);
    }
    let ctx = Context::default();
    ytm_ui::widgets::skeleton::set_immediate(&ctx);
    let mut state = PagesState::new();
    let mut painted = Painted::default();
    for frame in 0..4 {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
            time: Some(f64::from(frame)),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            pages::render(ui, &vm, &mut state);
        });
        output.textures_delta.clear();
        painted = Painted::default();
        for clipped in &output.shapes {
            collect(&clipped.shape, block, &mut painted);
        }
    }
    painted
}

fn text(painted: &Painted, wanted: &str) -> Rect {
    painted
        .texts
        .iter()
        .find(|(text, _)| text == wanted)
        .unwrap_or_else(|| panic!("no text {wanted:?} in {:?}", painted.texts))
        .1
}

/// A block stands where `wanted` is written: same line, same left edge.
fn line(page: &str, skeleton: &Painted, loaded: &Painted, wanted: &str) {
    let real = text(loaded, wanted);
    assert!(
        skeleton.blocks.iter().any(|block| (block.center().y - real.center().y).abs() <= 4.0
            && (block.left() - real.left()).abs() <= 4.0),
        "{page}: nothing at {wanted:?} {real:?}; blocks {:?}",
        skeleton.blocks
    );
}

/// A block surrounds the middle of `wanted` (buttons), or sits on it (columns).
fn over(page: &str, skeleton: &Painted, loaded: &Painted, wanted: &str) {
    let real = text(loaded, wanted);
    assert!(
        skeleton.blocks.iter().any(|block| block.contains(real.center())),
        "{page}: nothing over {wanted:?} {real:?}; blocks {:?}",
        skeleton.blocks
    );
}

#[test]
fn album_and_playlist_skeletons_line_up() {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let album = block_on(api.album("MPREb_demo_01", &cancel)).expect("album");
    let list = block_on(api.playlist("PLdemo_roadtrip", None, &cancel)).expect("playlist");
    let cases = [
        (
            "album",
            Route::Album { id: "MPREb_demo_01".into() },
            "ALBUM",
            album.title.clone(),
            album.tracks[1].clone(),
            LoadedPage::Album(album),
        ),
        (
            "playlist",
            Route::Playlist { id: "PLdemo_roadtrip".into() },
            "PLAYLIST",
            list.title.clone(),
            list.tracks[1].clone(),
            LoadedPage::Playlist(list),
        ),
    ];
    for (name, route, kind, title, track, page) in cases {
        let skeleton = paint(&route, None);
        let loaded = paint(&route, Some(page));
        line(name, &skeleton, &loaded, kind);
        line(name, &skeleton, &loaded, &title);
        line(name, &skeleton, &loaded, "Tracks");
        line(name, &skeleton, &loaded, &track.title);
        over(name, &skeleton, &loaded, "Play");
        let duration = ytm_ui::widgets::format_duration(track.duration_secs);
        over(name, &skeleton, &loaded, &duration);
    }
}

#[test]
fn artist_history_library_and_queue_rows_line_up() {
    let api = DemoApi::new();
    let cancel = Cancellation::new();

    let artist = block_on(api.artist("UCdemo_01", &cancel)).expect("artist");
    let route = Route::Artist { id: "UCdemo_01".into() };
    let (name, title) = (artist.name.clone(), artist.top_tracks[1].title.clone());
    let skeleton = paint(&route, None);
    let loaded = paint(&route, Some(LoadedPage::Artist(artist)));
    line("artist", &skeleton, &loaded, &name);
    line("artist", &skeleton, &loaded, &title);

    let history = block_on(api.history(None, &cancel)).expect("history");
    let title = history.groups[0].tracks[1].title.clone();
    let skeleton = paint(&Route::History, None);
    let loaded = paint(&Route::History, Some(LoadedPage::History(history)));
    line("history", &skeleton, &loaded, &title);

    let section = LibrarySection::Songs;
    let songs = block_on(api.library(section, None, &cancel)).expect("songs");
    let title = songs.tracks[1].title.clone();
    let route = Route::Library { section };
    let skeleton = paint(&route, None);
    let loaded = paint(&route, Some(LoadedPage::Library(songs)));
    line("library songs", &skeleton, &loaded, &title);

    let section = LibrarySection::Playlists;
    let playlists = block_on(api.library(section, None, &cancel)).expect("playlists");
    let title = playlists.items[1].title.clone();
    let route = Route::Library { section };
    let skeleton = paint(&route, None);
    let loaded = paint(&route, Some(LoadedPage::Library(playlists)));
    line("library playlists", &skeleton, &loaded, &title);

    let queue = block_on(api.queue(Some("demo_track_01"), None, None, &cancel)).expect("queue");
    let title = queue.up_next[1].track.title.clone();
    let skeleton = paint(&Route::Queue, None);
    let loaded = paint(&Route::Queue, Some(LoadedPage::Queue(queue)));
    line("queue", &skeleton, &loaded, "Up next");
    line("queue", &skeleton, &loaded, &title);
}

/// Frames of one app, as the shell runs them.
struct Live {
    ctx: Context,
    state: PagesState,
    time: f64,
}

impl Live {
    fn frame(&mut self, vm: &ViewModel, events: Vec<egui::Event>) -> (Painted, f32) {
        self.time += 0.1;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let mut opacity = 1.0;
        let mut output = self.ctx.run_ui(input, |ui| {
            pages::render(ui, vm, &mut self.state);
            opacity = ui.opacity();
        });
        output.textures_delta.clear();
        let tokens = ThemeTokens::dark();
        let block =
            tokens.surface_alt.to_color32().lerp_to_gamma(tokens.surface_raised.to_color32(), 0.5);
        let mut painted = Painted::default();
        for clipped in &output.shapes {
            collect(&clipped.shape, block, &mut painted);
        }
        (painted, opacity)
    }
}

#[test]
fn a_kept_page_shows_at_once_and_keeps_its_place_through_a_refresh() {
    let api = DemoApi::new();
    let cancel = Cancellation::new();
    let section = LibrarySection::Songs;
    let songs = Route::Library { section };
    let mut vm = ViewModel::new(ThemeTokens::dark());
    let account = block_on(api.account(&cancel)).expect("account");
    vm.apply_event(UiEvent::Account(account));
    let mut library = block_on(api.library(section, None, &cancel)).expect("songs");
    // Long enough to scroll.
    let one = library.tracks.clone();
    for copy in 0..4 {
        library.tracks.extend(one.iter().cloned().map(|mut track| {
            track.video_id = format!("{}-{copy}", track.video_id);
            track.title = format!("{} {copy}", track.title);
            track
        }));
    }
    let mut live = Live { ctx: Context::default(), state: PagesState::new(), time: 0.0 };
    ytm_ui::widgets::skeleton::set_still(&live.ctx, true);

    vm.navigate(songs.clone());
    vm.set_page(songs.clone(), LoadedPage::Library(library.clone()));
    live.frame(&vm, Vec::new());
    let over = egui::Event::PointerMoved(Pos2::new(500.0, 500.0));
    let wheel = egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -300.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    };
    live.frame(&vm, vec![over, wheel]);
    for _ in 0..10 {
        live.frame(&vm, Vec::new());
    }
    let (before, _) = live.frame(&vm, Vec::new());
    let title = before
        .texts
        .iter()
        .find(|(text, rect)| library.tracks.iter().any(|t| &t.title == text) && rect.top() > 300.0);
    let (title, place) = title.expect("a row in view").clone();
    assert!(library.tracks[0].title != title);
    assert!(before.texts.iter().all(|(text, _)| text != &library.tracks[0].title), "scrolled");

    // Away to a page that loads for a while, so its skeleton was seen.
    vm.navigate(Route::History);
    for _ in 0..3 {
        live.frame(&vm, Vec::new());
    }
    // Back, the kept copy with the click, as the controller sends it.
    vm.navigate(songs.clone());
    vm.set_page(songs.clone(), LoadedPage::Library(library.clone()));
    let (back, opacity) = live.frame(&vm, Vec::new());
    assert!(back.blocks.is_empty(), "no skeleton: {:?}", back.blocks);
    assert_eq!(opacity, 1.0, "no fade");
    assert_eq!(text(&back, &title), place, "where it was left");

    // The quiet refresh brings new data.
    let mut fresh = library.clone();
    let last = fresh.tracks.len() - 1;
    fresh.tracks[last].title = "Newly fetched".to_owned();
    vm.set_page(songs, LoadedPage::Library(fresh));
    let (after, opacity) = live.frame(&vm, Vec::new());
    assert!(after.blocks.is_empty());
    assert_eq!(opacity, 1.0);
    assert_eq!(text(&after, &title), place, "no jump");
}
