//! The card of the playing song, opened from the bottom left of the player bar.
//!
//! It always shows the song that plays: its cover, title and the way to its
//! artist and album.

use egui::{Area, Button, Frame, Id, Key, Modifiers, Order, Rect, RichText, Ui, vec2};

use crate::action::UiAction;
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::view_model::{SongLinks, ViewModel};
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::player_bar::{PlayerBarState, track_artwork};

/// Whether the card is open and what it shows.
#[derive(Debug, Default)]
pub struct NowCard {
    /// Where the clickable song is; set by the player bar each frame.
    pub(crate) trigger: Option<Rect>,
    /// The player bar's song was activated this frame.
    pub(crate) toggled: bool,
    open: bool,
}

impl NowCard {
    /// Opens the card, as activating the song does.
    pub fn open(&mut self) {
        self.open = true;
    }

    /// Whether the card is open.
    pub fn is_open(&self) -> bool {
        self.open
    }
}

/// What is known of the playing song's artists and album.
fn links_of(vm: &ViewModel, id: &str) -> SongLinks {
    if let Some(found) = vm.song_links.iter().find(|links| links.video_id == id) {
        return found.clone();
    }
    let Some(track) = vm.player.state.track.as_ref().filter(|t| t.id == id) else {
        return SongLinks::default();
    };
    let artist_id = (!track.channel_id.is_empty()).then(|| track.channel_id.clone());
    SongLinks {
        video_id: id.to_owned(),
        artists: (!track.author.is_empty())
            .then(|| (artist_id, track.author.clone()))
            .into_iter()
            .collect(),
        album: track
            .album
            .as_ref()
            .map(|a| (a.id.clone(), a.text.clone()))
            .or_else(|| track.album_id.clone().map(|id| (id, String::new()))),
    }
}

/// The page of an episode's show: by its own id when one is known, else a
/// search for its name.
fn show_route(vm: &ViewModel, links: &SongLinks, show: &str) -> Option<Route> {
    let linked = links
        .artists
        .iter()
        .filter_map(|(id, _)| id.as_deref())
        .chain(links.album.iter().map(|(id, _)| id.as_str()))
        .find(|id| id.starts_with("MPSP"));
    let saved = vm
        .library
        .playlists
        .iter()
        .find(|list| list.id.starts_with("MPSP") && list.title == show)
        .map(|list| list.id.as_str());
    match linked.or(saved) {
        Some(id) => Some(Route::Playlist { id: id.to_owned() }),
        None => (!show.is_empty())
            .then(|| Route::Search { query: show.to_owned(), filter: ytm_api::SearchFilter::All }),
    }
}

/// Draws the card when open. Call right after the player bar.
pub fn show_now_card(
    ui: &mut Ui,
    vm: &ViewModel,
    tokens: &ThemeTokens,
    bar: &mut PlayerBarState,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let toggled = std::mem::take(&mut bar.card.toggled);
    let track = vm.player.state.track.as_ref().filter(|_| !vm.player.state.ad_playing);
    let (Some(track), Some(trigger)) = (track, bar.card.trigger) else {
        bar.card.open = false;
        return actions;
    };
    if toggled {
        bar.card.open = !bar.card.open;
        // Looked up once, on this click, and only when something is missing.
        let complete = vm.song_links.iter().any(|links| links.video_id == track.id)
            || (!track.channel_id.is_empty() && track.album.is_some());
        if bar.card.open && !complete {
            actions.push(UiAction::ResolveSongLinks { video_id: track.id.clone() });
        }
    }
    if !bar.card.open {
        return actions;
    }
    if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        bar.card.open = false;
        return actions;
    }
    let id = track.id.as_str();
    let links = links_of(vm, id);
    let mut leave = None;
    let area = Area::new(Id::unique("now-card"))
        .order(Order::Foreground)
        // Full strength at once: a fade would cost frames and hide the card.
        .fade_in(false)
        .pivot(egui::Align2::LEFT_BOTTOM)
        .fixed_pos(trigger.left_top() - vec2(0.0, 10.0))
        .show(ui.ctx(), |ui| {
            Frame::popup(ui.style()).inner_margin(12.0).show(ui, |ui| {
                ui.set_width((ui.ctx().content_rect().width() - 48.0).clamp(120.0, 280.0));
                ui.horizontal(|ui| {
                    let (art, _) = ui.allocate_exact_size(vec2(64.0, 64.0), egui::Sense::hover());
                    let artwork = bar.artwork_override.clone().or_else(|| track_artwork(track));
                    let painter = ui.painter().clone();
                    paint_artwork(
                        &painter,
                        art,
                        &mut bar.images,
                        ui.ctx(),
                        artwork.as_ref(),
                        tokens,
                        ArtworkShape::Square,
                    );
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(RichText::new(&track.title).strong()).truncate());
                        ui.add(egui::Label::new(RichText::new(&track.author).weak()).truncate());
                    });
                });
                ui.add_space(4.0);
                // A podcast episode leads to its show.
                if let Some(show) = &track.podcast {
                    if let Some(route) = show_route(vm, &links, show)
                        && ui.button("Go to podcast").clicked()
                    {
                        leave = Some(route);
                    }
                    return;
                }
                let several = links.artists.len() > 1;
                for (artist_id, name) in &links.artists {
                    let label = if several {
                        format!("Go to artist: {name}")
                    } else {
                        "Go to artist".to_owned()
                    };
                    if ui.add(Button::new(label).truncate()).clicked() {
                        leave = Some(match artist_id {
                            Some(id) => Route::Artist { id: id.clone() },
                            None => Route::Search {
                                query: name.clone(),
                                filter: ytm_api::SearchFilter::Artists,
                            },
                        });
                    }
                }
                if let Some((album_id, _)) = &links.album
                    && ui.button("Go to album").clicked()
                {
                    leave = Some(Route::Album { id: album_id.clone() });
                }
            });
        });
    let outside = area.response.clicked_elsewhere() && !toggled;
    if let Some(route) = leave {
        actions.push(UiAction::Navigate(route));
        bar.card.open = false;
    } else if outside {
        bar.card.open = false;
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::player_bar::show_player_bar;
    use egui::{Context, Event, PointerButton, Pos2, RawInput, pos2};
    use ytm_core::{Album, PlayerState, Track, VideoState};

    struct App {
        ctx: Context,
        vm: ViewModel,
        bar: PlayerBarState,
        time: f64,
        nodes: Vec<(String, Rect, bool)>,
        width: f32,
    }

    impl App {
        fn new() -> Self {
            let ctx = Context::default();
            ctx.enable_accesskit();
            let tokens = ThemeTokens::dark();
            let mut app = Self {
                ctx,
                vm: ViewModel::new(tokens),
                bar: PlayerBarState::new(),
                time: 0.0,
                nodes: Vec::new(),
                width: 1200.0,
            };
            app.play("one", None);
            app
        }

        fn play(&mut self, id: &str, album: Option<&str>) {
            let mut track = Track::placeholder(id);
            track.title = format!("Title {id}");
            track.author = "Somebody".into();
            track.album = album.map(|name| Album { id: "MPREb_1".into(), text: name.to_owned() });
            self.vm.player.state = PlayerState {
                track_state: VideoState::Paused,
                track: Some(track),
                ..PlayerState::default()
            };
        }

        fn frame(&mut self, events: Vec<Event>) -> Vec<UiAction> {
            self.time += 0.1;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 700.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let tokens = self.vm.theme.clone();
            let mut actions = Vec::new();
            let mut output = self.ctx.run_ui(input, |ui| {
                ui.add_space(560.0);
                actions = show_player_bar(ui, &self.vm.player, &tokens, &mut self.bar);
                actions.extend(show_now_card(ui, &self.vm, &tokens, &mut self.bar));
            });
            output.textures_delta.clear();
            if let Some(update) = &output.platform_output.accesskit_update {
                self.nodes = update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        let b = node.bounds()?;
                        let rect = Rect::from_min_max(
                            pos2(b.x0 as f32, b.y0 as f32),
                            pos2(b.x1 as f32, b.y1 as f32),
                        );
                        Some((node.label()?.to_owned(), rect, node.is_disabled()))
                    })
                    .collect();
            }
            actions
        }

        fn find(&self, start: &str) -> Option<(Rect, bool)> {
            self.nodes.iter().find(|n| n.0.starts_with(start)).map(|n| (n.1, n.2))
        }

        fn click(&mut self, at: &str) -> Vec<UiAction> {
            let at = self.find(at).unwrap_or_else(|| panic!("no {at}: {:?}", self.nodes)).0;
            let button = |pressed| Event::PointerButton {
                pos: at.center(),
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            let mut actions = self.frame(vec![Event::PointerMoved(at.center()), button(true)]);
            actions.extend(self.frame(vec![button(false)]));
            actions.extend(self.frame(Vec::new()));
            actions
        }

        fn open(&mut self) -> Vec<UiAction> {
            self.frame(Vec::new());
            let actions = self.click("About the playing song");
            self.frame(Vec::new());
            actions
        }
    }

    #[test]
    fn cover_opens_the_album_without_opening_the_card() {
        let mut app = App::new();
        app.play("one", Some("Record"));
        app.frame(Vec::new());
        let actions = app.click("Open album");
        assert_eq!(actions, vec![UiAction::Navigate(Route::Album { id: "MPREb_1".into() })]);
        assert!(!app.bar.card.is_open(), "the cover must not open the card");
        let _ = app.click("About the playing song");
        assert!(app.bar.card.is_open(), "the words still open the card");
    }

    #[test]
    fn opening_looks_up_once_and_hides_an_unknown_album() {
        let mut app = App::new();
        let opened = app.open();
        let lookups =
            opened.iter().filter(|a| matches!(a, UiAction::ResolveSongLinks { .. })).count();
        assert_eq!(lookups, 1);
        assert!(app.find("Go to artist").is_some() && app.find("Go to album").is_none());
        app.play("two", None);
        for _ in 0..3 {
            assert!(app.frame(Vec::new()).is_empty(), "a song change looks nothing up");
        }
        app.vm.apply_event(crate::UiEvent::SongLinks(Box::new(SongLinks {
            video_id: "two".into(),
            artists: vec![(Some("UC1".into()), "A".into()), (Some("UC2".into()), "B".into())],
            album: Some(("MPREb_2".into(), "Record".into())),
        })));
        app.frame(Vec::new());
        assert!(app.find("Go to artist: A").is_some() && app.find("Go to artist: B").is_some());
        let gone = app.click("Go to album");
        assert!(gone.contains(&UiAction::Navigate(Route::Album { id: "MPREb_2".into() })));
        assert!(!app.bar.card.is_open());
    }

    #[test]
    fn the_song_stays_visible_and_clickable_down_to_the_smallest_window() {
        for width in [156.0, 240.0, 360.0, 480.0, 600.0, 760.0, 1200.0] {
            let mut app = App::new();
            app.width = width;
            app.open();
            assert!(app.bar.card.is_open(), "{width}");
            let (song, _) = app.find("About the playing song").expect("song");
            let play = app.find("Play").expect("play").0;
            assert!(song.width() >= 60.0 && song.left() >= 0.0, "{width}: {song:?}");
            assert!(song.right() <= play.left(), "{width}: {song:?} under {play:?}");
            assert!(play.right() <= width, "{width}: {play:?}");
        }
    }

    #[test]
    fn escape_and_a_click_outside_close_it() {
        let mut app = App::new();
        app.open();
        app.frame(vec![Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
        assert!(!app.bar.card.is_open());
        app.open();
        assert!(app.bar.card.is_open());
        let outside = pos2(900.0, 100.0);
        for pressed in [true, false] {
            app.frame(vec![
                Event::PointerMoved(outside),
                Event::PointerButton {
                    pos: outside,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ]);
        }
        assert!(!app.bar.card.is_open());
    }

    #[test]
    fn an_episode_offers_its_show() {
        let mut app = App::new();
        app.vm.player.state.track.as_mut().unwrap().podcast = Some("The Show".into());
        app.open();
        assert!(app.find("Go to artist").is_none() && app.find("Go to album").is_none());
        let actions = app.click("Go to podcast");
        assert!(actions.iter().any(|action| matches!(
            action,
            UiAction::Navigate(Route::Search { query, .. }) if query == "The Show"
        )));
    }
}
