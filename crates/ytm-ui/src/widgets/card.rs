//! Artwork-led shelf/search/library cards.

use crate::widgets::controls::HoverTip as _;
use egui::{
    Align, Color32, CornerRadius, Label, Layout, Rect, Response, RichText, Sense, Ui, UiBuilder,
    Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};
use ytm_api::{ItemKind, LikeState, MediaItem};

use crate::UiAction;
use crate::images::ArtworkStore;
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::icons::Icon;
use crate::widgets::intent::{clear_visible_prefetch, prefetch_on_rest, prefetch_when_visible};
use crate::widgets::judge::{self, GLYPH};
use crate::widgets::paint;
use crate::widgets::play_disc;
use crate::widgets::style::{
    accent_text, muted_text, paint_focus_ring, selection_fill, text_color,
};
use crate::widgets::tile::TileActions;

/// Fixed vertical space below the artwork for title and subtitle.
pub const CARD_TEXT_HEIGHT: f32 = 50.0;

/// Options for one card.
#[derive(Debug, Clone, Copy)]
pub struct CardOptions {
    /// Card width and square artwork size.
    pub width: f32,
    /// Render the subtitle line (artist/count/kind).
    pub show_subtitle: bool,
    /// Highlight as the currently playing item.
    pub is_current: bool,
    /// Like and add-to-playlist buttons on a playable cover (on hover/focus).
    pub quick: Option<TileActions>,
}

/// Outcome of rendering a card.
#[derive(Debug, Clone, Default)]
pub struct CardResponse {
    /// Action emitted by a click or keyboard activation.
    pub action: Option<UiAction>,
    /// Page to prefetch after the pointer or focus rests on the card.
    pub prefetch: Option<Route>,
    /// Page to prefetch after the card stayed on screen for a short settle.
    pub visible_prefetch: Option<Route>,
    /// The heart on the cover was activated.
    pub like: bool,
    /// Add to playlist on the cover was activated.
    pub add: bool,
    /// The card's response, for callers that attach a context menu.
    pub response: Option<Response>,
}

/// Total card height for a given width.
pub fn card_height(width: f32) -> f32 {
    width + CARD_TEXT_HEIGHT
}

/// The page a card opens, when it stands for something with a page.
///
/// The kind decides first: real album, artist and playlist cards also carry the
/// video id of their play button, which must not turn a click into playback.
/// Kinds the parser does not know are told apart by the id.
fn item_route(item: &MediaItem) -> Option<Route> {
    let browse = || item.browse_id.clone().unwrap_or_else(|| item.id.clone());
    match item.kind {
        ItemKind::Album => Some(Route::Album { id: browse() }),
        ItemKind::Artist => Some(Route::Artist { id: browse() }),
        ItemKind::Playlist | ItemKind::Mix | ItemKind::Podcast => Some(Route::Playlist {
            id: item.playlist_id.clone().unwrap_or_else(|| item.id.clone()),
        }),
        ItemKind::Category => {
            let id = item.browse_id.as_deref().or(item.playlist_id.as_deref()).unwrap_or(&item.id);
            if id.starts_with("MPRE") {
                Some(Route::Album { id: id.to_owned() })
            } else if id.starts_with("UC") {
                Some(Route::Artist { id: id.to_owned() })
            } else {
                let id = id.strip_prefix("VL").unwrap_or(id);
                ["PL", "RD", "OLAK", "MPSP"]
                    .iter()
                    .any(|prefix| id.starts_with(prefix))
                    .then(|| Route::Playlist { id: id.to_owned() })
            }
        }
        ItemKind::Song | ItemKind::Video | ItemKind::Upload | ItemKind::Episode => None,
    }
}

fn play_action(item: &MediaItem) -> Option<UiAction> {
    item.playable_video_id().map(|video_id| UiAction::PlayTrack {
        video_id: video_id.to_owned(),
        playlist_id: item.playlist_id.clone(),
        queue_index: None,
        as_video: item.kind == ItemKind::Video,
    })
}

/// The list a card with no video of its own plays.
fn list_id(item: &MediaItem) -> Option<&str> {
    match item.kind {
        ItemKind::Playlist | ItemKind::Mix => Some(item.playlist_id.as_deref().unwrap_or(&item.id)),
        ItemKind::Album => item.playlist_id.as_deref(),
        _ => None,
    }
}

/// Maps a card item to the action a click should emit.
///
/// Albums, artists, playlists and mixes open their page; everything else that
/// can be played plays.
pub fn item_action(item: &MediaItem) -> Option<UiAction> {
    item_route(item).map(UiAction::Navigate).or_else(|| play_action(item))
}

/// Shows one artwork card.
pub fn show_card(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    item: &MediaItem,
    options: CardOptions,
) -> CardResponse {
    let width = options.width.max(64.0);
    let total_height = card_height(width);
    let (rect, _) = ui.allocate_exact_size(vec2(width, total_height), Sense::hover());
    let id = ui.scope_id().with(("media-card", item.id.as_str(), item.kind, item.title.as_str()));
    // Every focusable widget of the card, in one place. Focus is read before
    // `interact`: on the frame Tab arrives, it already hands the focus on, and
    // the buttons it should go to must exist this frame.
    let [play_id, like_id, add_id] = ["play-button", "like", "add"].map(|name| id.with(name));
    let own = [id, play_id, like_id, add_id];
    let own_focused = ui.memory(|memory| memory.focused()).is_some_and(|id| own.contains(&id));
    let response = ui.interact(rect, id, Sense::click());
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("result.{:?}", item.kind),
        response.rect,
        response.has_focus()
    );
    // The play button above the card takes egui's hover, so ask for the rect.
    let hovered = response.hovered() || ui.rect_contains_pointer(rect);
    let pressed = response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let painter = ui.painter().clone();
    let bg_base = tokens.background.to_color32();
    let hot = hovered || focused || pressed;
    let hover = paint::transition(ui, response.id.with("hover"), hot);
    paint::hover_fill(&painter, rect.expand(4.0), 12.0, tokens, hover);
    let fill =
        if pressed { selection_fill(tokens, tokens.surface_alt.to_color32()) } else { bg_base };
    let art_rect = Rect::from_min_size(rect.min, vec2(width, width));
    paint_artwork(
        &painter,
        art_rect,
        images,
        ui.ctx(),
        item.artwork.as_ref(),
        tokens,
        if item.kind == ItemKind::Artist { ArtworkShape::Circle } else { ArtworkShape::Square },
    );

    paint::lift(&painter, art_rect, crate::widgets::artwork::cover_radius(art_rect), hover);
    let back = judge::tabbing_back(ui);
    let in_use = judge::in_use(ui, response.id, ui.rect_contains_pointer(rect), own_focused);
    // A card with a page of its own gets a real play button, and so does the
    // playing one, to pause it.
    let playable = item.playable_video_id().is_some() || list_id(item).is_some();
    let play_button = item_route(item).is_some() && playable;
    let clickable = play_button || (options.is_current && playable);
    let shows_play = item.kind.is_playable() || play_button;
    let fade = paint::transition(ui, response.id.with("play"), in_use && shows_play);
    let center = art_rect.center();
    let diameter = play_disc::diameter(width);
    let mut played = false;
    let face = play_disc::face(ui.ctx(), options.is_current, shows_play && (in_use || fade > 0.0));
    if let Some(icon) = face {
        let hit = Rect::from_center_size(center, Vec2::splat(diameter));
        let button =
            (clickable && (in_use || back)).then(|| ui.interact(hit, play_id, Sense::click()));
        let hot = button.as_ref().is_some_and(|b| b.hovered() || b.has_focus());
        // The playing song's disc is always there; the others fade in.
        let alpha = if options.is_current { 1.0 } else { fade };
        let rise = vec2(0.0, 6.0 * (1.0 - alpha));
        play_disc::paint(&painter, center + rise, diameter, icon, hot, alpha);
        if let Some(button) = button {
            if button.has_focus() {
                paint_focus_ring(&painter, hit, tokens);
            }
            let verb = play_disc::verb(ui.ctx(), options.is_current);
            let name = format!("{verb} {}", item.title);
            button.widget_info(|| WidgetInfo::labeled(Role::Button, true, name.clone()));
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("result.{:?}.play", item.kind),
                hit,
                button.has_focus()
            );
            played = button.hover_tip(verb).clicked();
        }
    } else if play_button && back {
        // Registered unseen, so Shift+Tab can step back onto it.
        ui.interact(Rect::from_center_size(center, Vec2::splat(diameter)), play_id, Sense::click());
    }
    if item.explicit {
        let badge = Rect::from_min_size(
            pos2(art_rect.right() - 26.0, art_rect.top() + 7.0),
            vec2(19.0, 17.0),
        );
        painter.rect_filled(badge, CornerRadius::same(4), Color32::from_black_alpha(180));
        painter.text(
            badge.center(),
            egui::Align2::CENTER_CENTER,
            "E",
            egui::FontId::proportional(13.0),
            Color32::from_white_alpha(240),
        );
    }

    let title_rect = Rect::from_min_max(
        pos2(rect.left(), rect.top() + width + 7.0),
        pos2(rect.right(), rect.top() + width + 25.0),
    );
    let title_bg = if hovered || focused || pressed { fill } else { bg_base };
    let title_color = if options.is_current {
        accent_text(tokens, title_bg)
    } else if hovered {
        Color32::WHITE
    } else {
        text_color(tokens, title_bg)
    };
    let mut title_ui =
        ui.new_child(UiBuilder::new().max_rect(title_rect).layout(Layout::top_down(Align::LEFT)));
    let shown_title = display_text(&item.title);
    title_ui.add(
        Label::new(
            RichText::new(shown_title.as_ref())
                .size(15.0)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::Medium,
                ))
                .color(title_color),
        )
        .truncate()
        .selectable(false),
    );
    if options.show_subtitle {
        let subtitle_rect = Rect::from_min_max(
            pos2(rect.left(), rect.top() + width + 26.0),
            pos2(rect.right(), rect.top() + width + CARD_TEXT_HEIGHT),
        );
        let subtitle_bg = if hovered || focused || pressed { fill } else { bg_base };
        let mut subtitle_ui = ui.new_child(
            UiBuilder::new().max_rect(subtitle_rect).layout(Layout::top_down(Align::LEFT)),
        );
        let shown_subtitle = display_text(&item.subtitle);
        subtitle_ui.add(
            Label::new(
                RichText::new(shown_subtitle.as_ref())
                    .size(13.5)
                    .color(muted_text(tokens, subtitle_bg)),
            )
            .truncate()
            .selectable(false),
        );
    }
    if focused {
        paint_focus_ring(&painter, rect.expand(2.0), tokens);
    }
    // Like and add along the foot of the cover, either side of the play
    // button's axis.
    let (mut like, mut add) = (false, false);
    if let Some(quick) = options.quick.filter(|_| item.kind.is_playable()) {
        let row = paint::transition(ui, response.id.with("row"), in_use);
        if row > 0.0 || in_use || back {
            let side = ((width - 14.0) / 4.0).clamp(24.0, GLYPH);
            let y = art_rect.bottom() - 5.0 - side * 0.5;
            let at = |dx: f32| Rect::from_center_size(pos2(center.x + dx, y), Vec2::splat(side));
            let out = side * 0.5 + 2.0;
            let look = judge::Look::on_art(tokens);
            let live = in_use || back;
            let liked = quick.like == LikeState::Liked;
            let label = if liked { "Remove like" } else { "Like" };
            like = judge::glyph(
                ui,
                at(-out),
                like_id,
                if liked { Icon::HeartFilled } else { Icon::Heart },
                look.plain,
                look,
                &format!("{label}: {}", item.title),
                label,
                !quick.blocked,
                live,
                row,
            );
            add = judge::glyph(
                ui,
                at(out),
                add_id,
                Icon::Plus,
                look.plain,
                look,
                &format!("Add to playlist: {}", item.title),
                "Add to playlist",
                !quick.blocked,
                live,
                row,
            );
        }
    }
    let keyboard = focused
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    let clicked = (response.clicked() || keyboard) && !like && !add;
    let action = if played && options.is_current {
        Some(UiAction::PlayPause)
    } else if played {
        play_action(item).or_else(|| {
            list_id(item).map(|id| UiAction::PlayPlaylist { playlist_id: id.to_owned() })
        })
    } else if clicked {
        item_action(item)
    } else {
        None
    };
    response.widget_info(|| {
        WidgetInfo::selected(
            Role::Button,
            true,
            options.is_current,
            format!("{} — {}", item.title, item.subtitle),
        )
    });
    let interacting = clicked || keyboard || played || like || add;
    let route = item_route(item);
    let action = action.or_else(|| {
        let video_id = item.playable_video_id().filter(|_| route.is_none())?;
        crate::widgets::intent::prepare_on_intent(ui, &response, video_id)
    });
    let prefetch = route.as_ref().and_then(|route| {
        prefetch_on_rest(ui, &response, route, interacting, hovered || focused || own_focused)
    });
    let visible_prefetch = if ui.clip_rect().intersects(rect) {
        route.as_ref().and_then(|route| {
            if prefetch.is_some() {
                clear_visible_prefetch(ui, &response);
                None
            } else {
                prefetch_when_visible(ui, &response, route, interacting)
            }
        })
    } else {
        None
    };
    CardResponse { action, prefetch, visible_prefetch, like, add, response: Some(response) }
}

/// Computes which cards intersect the horizontal viewport.
pub fn visible_card_range(
    viewport_min: f32,
    viewport_max: f32,
    card_width: f32,
    gap: f32,
    count: usize,
) -> std::ops::Range<usize> {
    if count == 0 || viewport_max <= viewport_min {
        return 0..0;
    }
    let stride = (card_width + gap).max(1.0);
    let first = ((viewport_min / stride).floor().max(0.0) as usize).min(count);
    let last = ((viewport_max / stride).ceil().max(1.0) as usize).min(count);
    first..last.max(first)
}

#[cfg(test)]
mod video_choice_tests {
    use super::*;

    #[test]
    fn only_a_video_item_is_played_as_a_video() {
        let api = ytm_api::DemoApi::new();
        let cancel = ytm_api::Cancellation::new();
        let home = ytm_core::testing::block_on(ytm_api::MusicApi::home(&api, None, &cancel));
        let mut item = home
            .unwrap()
            .shelves
            .into_iter()
            .flat_map(|shelf| shelf.items)
            .find(|item| item.playable_video_id().is_some())
            .unwrap();
        for (kind, video) in [(ItemKind::Song, false), (ItemKind::Video, true)] {
            item.kind = kind;
            let Some(UiAction::PlayTrack { as_video, .. }) = item_action(&item) else {
                panic!("not playable");
            };
            assert_eq!(as_video, video);
        }
    }
}

#[cfg(test)]
mod click_tests {
    use super::*;

    fn item(kind: ItemKind, id: &str) -> MediaItem {
        MediaItem {
            id: id.to_owned(),
            title: "Imaginal Disk".to_owned(),
            subtitle: "Magdalena Bay".to_owned(),
            kind,
            artwork: None,
            duration_secs: None,
            video_id: None,
            browse_id: None,
            playlist_id: None,
            explicit: false,
            play_count: None,
        }
    }

    fn opens(item: &MediaItem) -> Route {
        match item_action(item) {
            Some(UiAction::Navigate(route)) => route,
            other => panic!("{:?} did not open: {other:?}", item.kind),
        }
    }

    /// Real cards carry the video id of their play overlay.
    #[test]
    fn every_card_with_a_page_opens_it_even_with_a_video_id() {
        let cases = [
            (ItemKind::Album, "MPREb_4pL8gzRtw1p", "MPREb_4pL8gzRtw1p"),
            (ItemKind::Artist, "UCyyOqcHBFSbqhjZ9ZTaUrWQ", "UCyyOqcHBFSbqhjZ9ZTaUrWQ"),
            (ItemKind::Playlist, "OLAK5uy_kS3Hn6wX", "OLAK5uy_kS3Hn6wX"),
            (ItemKind::Mix, "RDAMVMdQw4w9WgXcQ", "RDAMVMdQw4w9WgXcQ"),
            (ItemKind::Podcast, "MPSPPLx1", "MPSPPLx1"),
            (ItemKind::Category, "MPREb_recap", "MPREb_recap"),
            (ItemKind::Category, "VLRDCLAK5uy_recap", "RDCLAK5uy_recap"),
            (ItemKind::Category, "PLrecap2026", "PLrecap2026"),
            (ItemKind::Category, "UCrecap", "UCrecap"),
            (ItemKind::Category, "MPSPPLx2", "MPSPPLx2"),
        ];
        for (kind, id, page) in cases {
            for video in [None, Some("dQw4w9WgXcQ".to_owned())] {
                let mut item = item(kind, id);
                item.video_id = video;
                let opened = match opens(&item) {
                    Route::Album { id } | Route::Artist { id } | Route::Playlist { id } => id,
                    other => panic!("{other:?}"),
                };
                assert_eq!(opened, page, "{kind:?}");
            }
        }
    }

    #[test]
    fn songs_play_and_an_unknown_card_plays_what_it_has() {
        let mut song = item(ItemKind::Song, "dQw4w9WgXcQ");
        song.browse_id = Some("MPREb_x".to_owned());
        assert!(matches!(item_action(&song), Some(UiAction::PlayTrack { .. })));
        let mut unknown = item(ItemKind::Category, "something");
        assert_eq!(item_action(&unknown).map(|_| ()), None);
        unknown.video_id = Some("dQw4w9WgXcQ".to_owned());
        assert!(matches!(item_action(&unknown), Some(UiAction::PlayTrack { .. })));
    }

    #[test]
    fn playing_card_has_no_accent_outline() {
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::default();
        let mut images = ArtworkStore::default();
        let card = item(ItemKind::Playlist, "PLdemo_roadtrip");
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 400.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            show_card(
                ui,
                &tokens,
                &mut images,
                &card,
                CardOptions { width: 160.0, show_subtitle: true, is_current: true, quick: None },
            );
        });
        out.textures_delta.clear();
        let accent = tokens.accent.to_color32();
        fn has_accent_stroke(shape: &egui::Shape, accent: Color32) -> bool {
            match shape {
                egui::Shape::Rect(rect) => rect.stroke.width > 0.0 && rect.stroke.color == accent,
                egui::Shape::Vec(shapes) => shapes.iter().any(|s| has_accent_stroke(s, accent)),
                _ => false,
            }
        }
        assert!(
            !out.shapes.iter().any(|clipped| has_accent_stroke(&clipped.shape, accent)),
            "the playing card still draws an accent outline"
        );
    }

    /// A click anywhere on the card opens; the hover button plays.
    #[test]
    fn a_click_on_cover_or_title_opens_and_the_play_button_plays() {
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::default();
        let mut images = ArtworkStore::default();
        let mut album = item(ItemKind::Album, "MPREb_4pL8gzRtw1p");
        album.video_id = Some("dQw4w9WgXcQ".to_owned());
        let width = 160.0;
        let mut time = 0.0;
        let mut frame = |events: Vec<egui::Event>| {
            time += 0.2;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 400.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let (mut action, mut origin) = (None, egui::Pos2::ZERO);
            let mut output = ctx.run_ui(input, |ui| {
                origin = ui.cursor().min;
                let options =
                    CardOptions { width, show_subtitle: true, is_current: false, quick: None };
                action = show_card(ui, &tokens, &mut images, &album, options).action;
            });
            output.textures_delta.clear();
            (action, origin)
        };
        let origin = frame(vec![]).1;
        let mut click = |at: egui::Pos2| {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(vec![egui::Event::PointerMoved(at)]);
            frame(vec![]);
            let down = frame(vec![button(true)]).0;
            down.or(frame(vec![button(false)]).0)
        };
        for at in [vec2(30.0, 30.0), vec2(20.0, width + 15.0), vec2(20.0, width + 34.0)] {
            assert!(
                matches!(click(origin + at), Some(UiAction::Navigate(Route::Album { .. }))),
                "{at:?}"
            );
        }
        let play = origin + vec2(width * 0.5, width * 0.5);
        assert!(matches!(click(play), Some(UiAction::PlayTrack { .. })));
    }
}
