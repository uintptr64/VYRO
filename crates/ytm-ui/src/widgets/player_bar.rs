//! Persistent bottom player bar: artwork, metadata, transport, seek, volume,
//! like, shuffle, repeat, lyrics and queue entry points.
//!
//! Ads are shown honestly: the bar labels the ad, disables skipping/seeking and
//! shows the ad's own clock.

use crate::widgets::controls::HoverTip as _;
use crate::widgets::volume;
use egui::{
    CornerRadius, Key, Layout, Rect, RichText, Sense, Stroke, Ui, UiBuilder, Vec2, WidgetInfo,
    accesskit::Role, pos2, vec2,
};
use ytm_api::LikeTarget;
use ytm_core::speed::{
    PLAYBACK_SPEED_CHOICES, clamp_playback_speed, playback_speed_key, playback_speed_label,
};
use ytm_core::volume::VOLUME_KEY_STEP;
use ytm_core::{LikeStatus, RepeatMode, Track, VideoState};

use crate::UiAction;
use crate::images::ArtworkStore;
use crate::route::Route;
use crate::theme::ThemeTokens;
use crate::view_model::{PlayerAvailability, PlayerView};
use crate::widgets::artwork::{ArtworkShape, paint_artwork};
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{ButtonKind, button, icon_button_at, menu_entry};
use crate::widgets::fonts::{FontState, ensure_for_texts};
use crate::widgets::format_time;
use crate::widgets::icons::{Icon, paint_icon};
use crate::widgets::motion;
use crate::widgets::paint;
use crate::widgets::style::{
    danger_text, muted_text, on_fill, paint_focus_ring, paint_focus_ring_radius, text_color,
    warning_text,
};
use crate::widgets::tile::{elided, elided_weight};

/// Takes the artist's line while a Premium song is being fetched.
const PREPARING: &str = "Preparing Premium...";

/// Takes the artist's line while a playing song waits for data.
const WAITING: &str = "Waiting for the connection…";

/// Height of the player bar panel.
pub const PLAYER_BAR_HEIGHT: f32 = 88.0;

/// Size of the stream quality line under the artist.
const QUALITY_SIZE: f32 = 11.5;
/// Narrower text than this leaves the line out and keeps two lines; above it
/// the line still shows only when it fits whole.
const QUALITY_ROOM: f32 = 76.0;

/// Persistent state for the player bar (drag rails, artwork).
#[derive(Default)]
pub struct PlayerBarState {
    /// Decoded artwork store shared/reused by the bar.
    pub images: ArtworkStore,
    /// Lazy system font state for non-Latin titles.
    pub fonts: FontState,
    /// Fraction while dragging the seek rail; `None` when not dragging.
    pub dragging_seek: Option<f64>,
    /// Volume value while dragging the volume rail; `None` when not dragging.
    pub dragging_volume: Option<u8>,
    /// When the chosen sleep timer ends (UI time) and its length in minutes.
    sleep: Option<(f64, u32)>,
    /// Fallback artwork for hosts whose player state has no thumbnail URL (for
    /// example the offline demo, whose covers are generated).
    pub artwork_override: Option<ytm_api::Artwork>,
    /// The song shown now and the one before it, to fade between.
    song: Option<Song>,
    before: Option<Song>,
    /// The card of the playing song.
    pub card: crate::widgets::now_card::NowCard,
}

impl PlayerBarState {
    /// A fresh player bar state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Hidden window: keeps the fonts and the cover on screen.
    pub fn release_hidden(&mut self) {
        self.images.release_hidden();
        self.dragging_seek = None;
        self.dragging_volume = None;
    }

    /// Releases artwork textures, worker threads, fallback font data and the
    /// glyph atlas, after a lost graphics device.
    pub fn release_resources(&mut self, ctx: &egui::Context) {
        self.images.release_resources();
        self.fonts.release(ctx);
        self.dragging_seek = None;
        self.dragging_volume = None;
        ctx.request_repaint();
    }
}

const SLEEP_CHOICES: [(Option<u32>, &str); 5] = [
    (None, "Off"),
    (Some(15), "15 minutes"),
    (Some(30), "30 minutes"),
    (Some(45), "45 minutes"),
    (Some(60), "1 hour"),
];

/// The sleep timer's choices, with the time left while one is running.
fn sleep_menu(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PlayerBarState,
    now: f64,
    actions: &mut Vec<UiAction>,
) {
    ui.set_width(180.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    let heading = match state.sleep {
        Some((until, _)) => {
            format!("Sleep timer: {} min left", ((until - now) / 60.0).ceil().max(1.0))
        }
        None => "Sleep timer".to_owned(),
    };
    ui.horizontal(|ui| {
        ui.add_space(10.0);
        let color = muted_text(tokens, tokens.surface.to_color32());
        ui.label(egui::RichText::new(heading).size(13.0).color(color));
    });
    let chosen = state.sleep.map(|(_, minutes)| minutes);
    for (minutes, label) in SLEEP_CHOICES {
        let entry = menu_entry(ui, tokens, None, label, None, false);
        let selected = chosen == minutes;
        entry
            .response
            .widget_info(|| WidgetInfo::selected(Role::MenuItemRadio, true, selected, label));
        // A check mark, so the choice does not rely on colour.
        if selected {
            let rect = entry.response.rect;
            let mark = Rect::from_center_size(
                pos2(rect.right() - 18.0, rect.center().y),
                Vec2::splat(16.0),
            );
            paint_icon(ui.painter(), mark, Icon::Check, tokens.text.to_color32());
        }
        if entry.response.clicked() {
            state.sleep = minutes.map(|m| (now + f64::from(m) * 60.0, m));
            actions.push(UiAction::SetSleepTimer { minutes });
            ui.close();
        }
    }
}

/// The playback speed choices, shown in the player bar's speed menu.
fn speed_menu(ui: &mut Ui, tokens: &ThemeTokens, current: f32, actions: &mut Vec<UiAction>) {
    ui.set_width(160.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.horizontal(|ui| {
        ui.add_space(10.0);
        let color = muted_text(tokens, tokens.surface.to_color32());
        ui.label(RichText::new("Playback speed").size(13.0).color(color));
    });
    let current = clamp_playback_speed(current);
    for speed in PLAYBACK_SPEED_CHOICES {
        let label = playback_speed_label(speed);
        let entry = menu_entry(ui, tokens, None, &label, None, false);
        let selected = (current - speed).abs() < 0.005;
        entry.response.widget_info(|| {
            WidgetInfo::selected(Role::MenuItemRadio, true, selected, label.clone())
        });
        crate::probe_record!(
            ui.ctx(),
            "main",
            &format!("menu.speed.{}", playback_speed_key(speed)),
            entry.response.rect,
            entry.has_focus()
        );
        if selected {
            let rect = entry.response.rect;
            let mark = Rect::from_center_size(
                pos2(rect.right() - 18.0, rect.center().y),
                Vec2::splat(16.0),
            );
            paint_icon(ui.painter(), mark, Icon::Check, tokens.text.to_color32());
        }
        if entry.clicked() {
            actions.push(UiAction::SetPlaybackSpeed(speed));
            ui.close();
        }
    }
}

/// The compact current-speed button that opens [`speed_menu`].
fn speed_button_at(
    ui: &mut Ui,
    rect: Rect,
    tokens: &ThemeTokens,
    label: &str,
    accessible: &str,
    enabled: bool,
) -> egui::Response {
    let response = ui.interact(rect, ui.scope_id().with("player-speed"), Sense::click());
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let painter = ui.painter().clone();
    let radius = 8.0;
    let hover = paint::transition(ui, response.id.with("hover"), hovered || focused);
    let base = tokens.surface_alt.to_color32();
    let raised = tokens.surface_raised.to_color32();
    let fill = if !enabled {
        base
    } else if pressed {
        raised
    } else {
        paint::mix(base, raised, hover.max(if focused { 0.5 } else { 0.0 }))
    };
    paint::control(&painter, rect, radius, fill, tokens);
    let color = if enabled {
        crate::widgets::style::text_color(tokens, fill)
    } else {
        muted_text(tokens, fill)
    };
    let font = egui::FontId::proportional(13.5);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, label, font, color);
    if focused {
        paint_focus_ring_radius(&painter, rect, radius as u8, tokens);
    }
    let response = if enabled { response.hover_tip(accessible.to_owned()) } else { response };
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, accessible.to_owned()));
    response
}

struct RailOutput {
    commit_fraction: Option<f64>,
}

#[allow(clippy::too_many_arguments)]
fn drag_rail(
    ui: &mut Ui,
    rect: Rect,
    id: egui::Id,
    fraction: f64,
    step: f64,
    enabled: bool,
    tokens: &ThemeTokens,
    label: &str,
    active: &mut Option<f64>,
) -> RailOutput {
    let hit = rect.expand2(vec2(4.0, 12.0));
    let response =
        ui.interact(hit, id, if enabled { Sense::click_and_drag() } else { Sense::hover() });
    let hovered = enabled && response.hovered();
    let focused = response.has_focus();
    let pointer_fraction = response.interact_pointer_pos().map(|pos| {
        if rect.width() <= 0.0 {
            0.0
        } else {
            ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64
        }
    });
    let dragging = enabled && (response.dragged() || response.is_pointer_button_down_on());
    if enabled && response.drag_started() {
        *active = pointer_fraction;
    } else if dragging
        && active.is_some()
        && let Some(f) = pointer_fraction
    {
        *active = Some(f);
    }
    let shown_fraction = active.unwrap_or(fraction).clamp(0.0, 1.0);
    let mut commit_fraction = None;
    if enabled {
        if response.drag_stopped() {
            commit_fraction = active.take().or(pointer_fraction);
        } else if response.clicked() {
            commit_fraction = pointer_fraction;
        }
        if focused {
            let direction_key = if ui.input(|i| i.key_pressed(Key::ArrowLeft)) {
                Some(-1.0)
            } else if ui.input(|i| i.key_pressed(Key::ArrowRight)) {
                Some(1.0)
            } else {
                None
            };
            if let Some(direction) = direction_key {
                let target = (fraction + direction * step).clamp(0.0, 1.0);
                commit_fraction = Some(target);
            }
        }
    }
    let painter = ui.painter().clone();
    let under = paint::transition(ui, id.with("grow"), enabled && (hovered || dragging || focused));
    let rect = rect.expand2(vec2(0.0, under));
    let radius = CornerRadius::same((rect.height() * 0.5).round() as u8);
    // A wash of white, so the rail shows on both ends of the bar.
    painter.rect_filled(rect, radius, tokens.text.with_alpha(40).to_color32());
    if shown_fraction > 0.0 {
        let filled = Rect::from_min_size(
            rect.min,
            vec2(rect.width() * shown_fraction as f32, rect.height()),
        );
        if enabled {
            paint::gradient_rect(
                &painter,
                filled,
                rect.height() * 0.5,
                paint::accent_stops(tokens),
            );
        } else {
            painter.rect_filled(filled, radius, tokens.border_strong.to_color32());
        }
    }
    let knob = paint::transition(
        ui,
        id.with("knob"),
        enabled && (hovered || focused || dragging || active.is_some()),
    );
    if knob > 0.0 {
        let knob_center = pos2(rect.left() + rect.width() * shown_fraction as f32, rect.center().y);
        paint::gradient_circle(&painter, knob_center, 8.0 * knob, paint::accent_stops(tokens));
        painter.circle_filled(knob_center, 4.0 * knob, tokens.text.to_color32());
    }
    if focused {
        paint_focus_ring(&painter, rect.expand2(vec2(2.0, 4.0)), tokens);
    }
    response.widget_info(|| WidgetInfo::slider(enabled, shown_fraction, label.to_owned()));
    let _ = response;
    RailOutput { commit_fraction }
}

/// What the left of the bar shows of one song.
#[derive(Clone, PartialEq)]
struct Song {
    title: String,
    artist: String,
    artwork: Option<ytm_api::Artwork>,
}

/// Narrower bars than this drop the volume, side buttons, shuffle and repeat.
const COMPACT_BELOW: f32 = 600.0;
/// Narrower ones than this keep only play beside the song.
const SKIPS_FROM: f32 = 360.0;

/// Renders the player bar and returns actions emitted by its controls.
pub fn show_player_bar(
    ui: &mut Ui,
    player: &PlayerView,
    tokens: &ThemeTokens,
    state: &mut PlayerBarState,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let state_ref = &player.state;
    let now = ui.input(|input| input.time);
    let track = state_ref.track.as_ref();
    let title = track
        .map(|t| t.title.as_str())
        .filter(|title| !title.is_empty())
        .unwrap_or("Nothing playing");
    let artist = track.map(|t| t.author.as_str()).filter(|artist| !artist.is_empty()).unwrap_or("");
    let unavailable_reason = match &player.availability {
        PlayerAvailability::Unavailable { reason } => Some(reason.as_str()),
        _ => None,
    };
    ensure_for_texts(ui.ctx(), &mut state.fonts, [title, artist]);
    if let Some(reason) = unavailable_reason {
        ensure_for_texts(ui.ctx(), &mut state.fonts, [reason]);
    }

    let width = ui.available_width();
    let (bar_rect, _) = ui.allocate_exact_size(vec2(width, PLAYER_BAR_HEIGHT), Sense::hover());
    let painter = ui.painter().clone();
    let bg = tokens.surface.to_color32();
    let is_ad = state_ref.ad_playing;
    let has_track = track.is_some();
    // A stalled song keeps its Pause button, but nothing moves as if it played.
    let stalled = state_ref.stalled;
    let playing = stalled || state_ref.track_state == VideoState::Playing;
    crate::widgets::playing::set_playing(ui.ctx(), playing && !stalled);
    let buffering = !stalled && state_ref.track_state == VideoState::Buffering;
    let interactive = !is_ad && unavailable_reason.is_none();

    // Give the title/artist room to breathe on wide bars, without letting the
    // metadata push into the transport or the right-hand controls.
    let left_w = (width * 0.30).clamp(180.0, 360.0).min(width * 0.36);
    // A narrow window keeps the song: the volume and side buttons go first,
    // then shuffle and repeat, then previous and next.
    let compact = width < COMPACT_BELOW;
    let skips = width >= SKIPS_FROM;
    let right_w = if compact { 0.0 } else { (width * 0.27).clamp(150.0, 280.0).min(width * 0.32) };
    let pad = 12.0;
    let gap = 10.0;
    let right_rect = Rect::from_min_size(
        pos2(bar_rect.right() - pad - right_w, bar_rect.top()),
        vec2(right_w, bar_rect.height()),
    );
    let transport_w = if skips { 112.0 } else { 40.0 };
    let left_w = if compact { (width - pad * 2.0 - gap - transport_w).max(40.0) } else { left_w };
    let left_rect = Rect::from_min_size(pos2(pad, bar_rect.top()), vec2(left_w, bar_rect.height()));
    let center_left = left_rect.right() + gap;
    let center_right = if compact {
        bar_rect.right() - pad
    } else {
        (right_rect.left() - gap).max(center_left + 120.0)
    };
    let center_rect = Rect::from_min_max(
        pos2(center_left, bar_rect.top()),
        pos2(center_right, bar_rect.bottom()),
    );

    // --- Left: artwork + title/artist + like --------------------------------
    let art_side = if skips { 50.0 } else { 40.0 };
    let art_rect = Rect::from_min_size(
        pos2(left_rect.left(), left_rect.center().y - art_side * 0.5),
        Vec2::splat(art_side),
    );
    let album_id = if has_track && !is_ad { track.and_then(track_album_id) } else { None };
    if is_ad {
        painter.rect_filled(art_rect, CornerRadius::same(7), tokens.surface_alt.to_color32());
        let badge_rect = Rect::from_center_size(art_rect.center(), vec2(28.0, 18.0));
        painter.rect_filled(badge_rect, CornerRadius::same(4), tokens.warning.to_color32());
        painter.text(
            badge_rect.center(),
            egui::Align2::CENTER_CENTER,
            "AD",
            egui::FontId::proportional(13.0),
            on_fill(tokens.warning.to_color32(), tokens),
        );
    } else {
        let artwork = state.artwork_override.clone().or_else(|| track.and_then(track_artwork));
        let song =
            Song { title: title.to_owned(), artist: artist.to_owned(), artwork: artwork.clone() };
        if state
            .song
            .as_ref()
            .is_none_or(|shown| shown.title != song.title || shown.artist != song.artist)
        {
            state.before = state.song.take();
        }
        state.song = Some(song);
        let fade = motion::changed(
            ui.ctx(),
            egui::Id::unique("ytm-bar-song"),
            (title, artist),
            motion::FADE,
        );
        if fade >= 1.0 {
            state.before = None;
        }
        let mut art_painter = painter.clone();
        if let Some(before) = &state.before {
            paint_artwork(
                &painter,
                art_rect,
                &mut state.images,
                ui.ctx(),
                before.artwork.as_ref(),
                tokens,
                ArtworkShape::Square,
            );
            art_painter.multiply_opacity(fade);
        }
        paint_artwork(
            &art_painter,
            art_rect,
            &mut state.images,
            ui.ctx(),
            artwork.as_ref(),
            tokens,
            ArtworkShape::Square,
        );
    }
    // The cover opens the album unless the song is known to have none. A window too
    // narrow for the words keeps the cover for the song itself.
    let words = left_rect.right() - art_rect.right() - 18.0;
    let cover = track.filter(|_| !is_ad).is_some_and(|track| {
        album_id.is_some()
            || (words >= 60.0
                && track.podcast.is_none()
                && state.card.no_album.as_ref() != Some(&track.id))
    });
    if cover {
        let response = ui.interact(art_rect, ui.scope_id().with("player-cover"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Open album"));
        crate::probe_record!(ui.ctx(), "main", "playerbar.cover", art_rect, response.has_focus());
        if response.has_focus() {
            paint_focus_ring(&painter, art_rect, tokens);
        }
        let response =
            response.on_hover_cursor(egui::CursorIcon::PointingHand).hover_tip("Open album");
        let keyboard = response.has_focus()
            && ui.input(|input| input.key_pressed(Key::Enter) || input.key_pressed(Key::Space));
        if response.clicked() || keyboard {
            match album_id {
                Some(id) => {
                    actions.push(UiAction::Navigate(Route::Album { id: id.to_owned() }));
                }
                None => state.card.album_asked = true,
            }
        }
    }
    let show_like = width >= 760.0;
    let like_rect = Rect::from_center_size(
        pos2(left_rect.right() - 16.0, left_rect.center().y),
        Vec2::splat(32.0),
    );
    let text_left = art_rect.right() + 10.0;
    let text_right = if show_like {
        (like_rect.left() - 4.0).max(text_left + 40.0)
    } else {
        (left_rect.right() - 8.0).max(text_left + 40.0)
    };
    let (display_title, display_artist, title_color, artist_color) = if is_ad {
        (
            "Advertisement",
            "Playback resumes after the ad",
            warning_text(tokens, bg),
            muted_text(tokens, bg),
        )
    } else if let Some(reason) = unavailable_reason {
        ("Playback unavailable", reason, danger_text(tokens, bg), muted_text(tokens, bg))
    } else if stalled && has_track {
        (title, WAITING, text_color(tokens, bg), muted_text(tokens, bg))
    } else if buffering {
        (title, "Buffering…", text_color(tokens, bg), muted_text(tokens, bg))
    } else if let Some(track) = track {
        let artist_line = if artist.is_empty() { "Unknown artist" } else { artist };
        (track.title.as_str(), artist_line, text_color(tokens, bg), muted_text(tokens, bg))
    } else {
        (
            "Nothing playing",
            match player.availability {
                PlayerAvailability::Starting => "Starting playback…",
                _ => "Pick a song to get started",
            },
            text_color(tokens, bg),
            muted_text(tokens, bg),
        )
    };
    // The third line, only while a song really plays and there is room for it:
    // narrow bars lose it first, and the two others stay where they were.
    let line_room = text_right - text_left;
    let three_lines = line_room >= QUALITY_ROOM;
    let middle = left_rect.center().y;
    let (title_top, artist_top) =
        if three_lines { (middle - 25.0, middle - 7.0) } else { (middle - 18.0, middle + 2.0) };
    // The song's own button has the one tooltip; a bare label keeps egui's,
    // which comes only when the text is cut.
    let has_song = has_track && !is_ad;
    let title_rect =
        Rect::from_min_max(pos2(text_left, title_top), pos2(text_right, title_top + 18.0));
    let mut title_ui = ui.new_child(
        UiBuilder::new().max_rect(title_rect).layout(Layout::top_down(egui::Align::LEFT)),
    );
    // A new song's words come up as the old ones leave.
    let fade =
        motion::changed(ui.ctx(), egui::Id::unique("ytm-bar-song"), (title, artist), motion::FADE);
    if let Some(before) = state.before.as_ref().filter(|_| !is_ad) {
        let old = painter.with_clip_rect(Rect::from_min_max(
            pos2(text_left, title_top),
            pos2(text_right, artist_top + 17.0),
        ));
        let ink = text_color(tokens, bg).gamma_multiply(1.0 - fade);
        let old_artist_color = muted_text(tokens, bg).gamma_multiply(1.0 - fade);
        let old_title = elided_weight(
            ui,
            &before.title,
            (15.0, crate::widgets::fonts::Weight::Medium),
            ink,
            line_room.max(1.0),
            1,
        );
        old.galley(pos2(text_left, title_top), old_title, ink);
        let old_artist = elided(ui, &before.artist, 13.5, old_artist_color, line_room.max(1.0), 1);
        old.galley(pos2(text_left, artist_top), old_artist, old_artist_color);
        title_ui.multiply_opacity(fade);
    }
    let shown_title = display_text(display_title);
    let title_font = egui::FontId::new(
        15.0,
        crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Medium),
    );
    title_ui.add(
        egui::Label::new(
            RichText::new(shown_title.as_ref()).font(title_font.clone()).color(title_color),
        )
        .selectable(false)
        .truncate()
        .show_tooltip_when_elided(!has_song),
    );
    let artist_rect =
        Rect::from_min_max(pos2(text_left, artist_top), pos2(text_right, artist_top + 17.0));
    let mut artist_ui = ui.new_child(
        UiBuilder::new().max_rect(artist_rect).layout(Layout::top_down(egui::Align::LEFT)),
    );
    artist_ui.multiply_opacity(if state.before.is_some() { fade } else { 1.0 });
    let display_artist = if player.preparing { PREPARING } else { display_artist };
    let shown_artist = display_text(display_artist);
    artist_ui.add(
        egui::Label::new(RichText::new(shown_artist.as_ref()).size(13.5).color(artist_color))
            .selectable(false)
            .truncate()
            .show_tooltip_when_elided(!has_song),
    );
    let settled =
        has_song && !stalled && !buffering && !player.preparing && unavailable_reason.is_none();
    if three_lines
        && settled
        && let Some(line) = player
            .stream_detail
            .as_deref()
            .and_then(|detail| quality_line(&painter, detail, line_room))
    {
        painter.text(
            pos2(text_left, middle + 18.0),
            egui::Align2::LEFT_CENTER,
            line,
            egui::FontId::proportional(QUALITY_SIZE),
            muted_text(tokens, bg),
        );
    }
    // Cover, title and artist are one button that opens the song's card; when
    // the cover opens the album instead, the card's button starts at the words.
    state.card.trigger = None;
    if has_track && !is_ad {
        let song_left = if cover { text_left } else { art_rect.left() };
        let song = Rect::from_min_max(
            pos2(song_left, art_rect.top()),
            pos2(text_right, art_rect.bottom()),
        );
        state.card.trigger = Some(song);
        let response = ui.interact(song, ui.scope_id().with("player-song"), Sense::click());
        if response.has_focus() {
            paint_focus_ring(&painter, song, tokens);
        }
        let full_artist = if artist.is_empty() { "Unknown artist" } else { artist };
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::accesskit::Role::Button,
                true,
                format!("About the playing song: {title} — {full_artist}"),
            )
        });
        crate::probe_record!(ui.ctx(), "main", "playerbar.song", song, response.has_focus());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        let cut = |text: &str, font: egui::FontId| {
            painter.layout_no_wrap(text.to_owned(), font, egui::Color32::PLACEHOLDER).size().x
                > line_room
        };
        if !state.card.is_open()
            && (cut(&shown_title, title_font)
                || cut(&shown_artist, egui::FontId::proportional(13.5)))
        {
            response.clone().hover_tip(format!("{title}\n{full_artist}"));
        }
        state.card.toggled |= response.clicked();
    }
    let liked = track.is_some_and(|track| track.like_status == LikeStatus::Like);
    let like_enabled = has_track && !is_ad && interactive;
    if show_like {
        let like_control = icon_button_at(
            ui,
            like_rect,
            ui.scope_id().with("player-like"),
            tokens,
            if liked { Icon::HeartFilled } else { Icon::Heart },
            if liked { "Remove from liked songs" } else { "Like current track" },
            liked,
            like_enabled,
        );
        if like_control.clicked()
            && let Some(track) = track
        {
            actions.push(UiAction::SetLike {
                target: LikeTarget::Track { video_id: track.id.clone() },
                state: if liked {
                    ytm_api::LikeState::Indifferent
                } else {
                    ytm_api::LikeState::Liked
                },
            });
        }
    }

    // --- Center: transport + seek row ----------------------------------------
    // Without the seek row under them the buttons sit in the middle.
    let seek_fits = center_rect.width() >= 150.0;
    let transport_y =
        if seek_fits { center_rect.top() + 8.0 } else { center_rect.center().y - 20.0 };
    let primary_size = 40.0;
    let small = 32.0;
    let spacing = 4.0;
    let transport_width = match (compact, skips) {
        (false, _) => small * 4.0 + primary_size + spacing * 4.0,
        (true, true) => small * 2.0 + primary_size + spacing * 2.0,
        (true, false) => primary_size,
    };
    let retry_needed = unavailable_reason.is_some() && !is_ad;
    let narrow_retry = center_rect.width() < 300.0;
    // No room for it beside the song in the narrowest bars.
    let retry_shown = retry_needed && !compact;
    let try_again_width = match (retry_shown, narrow_retry) {
        (true, true) => 32.0,
        (true, false) => 108.0,
        _ => 0.0,
    };
    let total_transport_width =
        transport_width + if retry_shown { spacing + try_again_width } else { 0.0 };
    let mut x = center_rect.center().x - total_transport_width * 0.5;
    let button_rect = |x: f32, size: f32| -> Rect {
        Rect::from_min_size(pos2(x, transport_y + (primary_size - size) * 0.5), Vec2::splat(size))
    };
    if !compact {
        let shuffle_on = state_ref.queue.as_ref().is_some_and(|queue| queue.shuffle_enabled);
        let shuffle = icon_button_at(
            ui,
            button_rect(x, small),
            ui.scope_id().with("player-shuffle"),
            tokens,
            Icon::Shuffle,
            "Shuffle",
            shuffle_on,
            interactive && has_track,
        );
        if shuffle.clicked() {
            actions.push(UiAction::ToggleShuffle);
        }
        x += small + spacing;
    }
    if skips {
        let prev_enabled = interactive && has_track;
        let previous = icon_button_at(
            ui,
            button_rect(x, small),
            ui.scope_id().with("player-previous"),
            tokens,
            Icon::Previous,
            "Previous track",
            false,
            prev_enabled,
        );
        if previous.clicked() {
            actions.push(UiAction::Previous);
        }
        x += small + spacing;
    }
    let primary_rect = button_rect(x, primary_size);
    let primary_enabled = has_track && (is_ad || interactive || unavailable_reason.is_some());
    let primary = circle_primary_button(
        ui,
        primary_rect,
        tokens,
        if buffering {
            Icon::Buffering
        } else if playing {
            Icon::Pause
        } else {
            Icon::Play
        },
        if playing { "Pause" } else { "Play" },
        primary_enabled,
    );
    crate::probe_record!(ui.ctx(), "main", "playerbar.play", primary.rect(), primary.has_focus());
    if primary.clicked() {
        actions.push(UiAction::PlayPause);
    }
    x += primary_size + spacing;
    if skips {
        let next = icon_button_at(
            ui,
            button_rect(x, small),
            ui.scope_id().with("player-next"),
            tokens,
            Icon::Next,
            "Next track",
            false,
            interactive && has_track,
        );
        if next.clicked() {
            actions.push(UiAction::Next);
        }
        x += small + spacing;
    }
    if !compact {
        let repeat_mode =
            state_ref.queue.as_ref().map(|queue| queue.repeat_mode).unwrap_or(RepeatMode::Unknown);
        let repeat_on = matches!(repeat_mode, RepeatMode::All | RepeatMode::One);
        let repeat = icon_button_at(
            ui,
            button_rect(x, small),
            ui.scope_id().with("player-repeat"),
            tokens,
            if repeat_mode == RepeatMode::One { Icon::RepeatOne } else { Icon::Repeat },
            match repeat_mode {
                RepeatMode::One => "Repeat one",
                RepeatMode::All => "Repeat all",
                _ => "Repeat off",
            },
            repeat_on,
            interactive && has_track,
        );
        if repeat.clicked() {
            actions.push(UiAction::CycleRepeatMode);
        }
    }
    if retry_shown {
        x += small + spacing;
        if narrow_retry {
            let retry = icon_button_at(
                ui,
                button_rect(x, small),
                ui.scope_id().with("player-retry"),
                tokens,
                Icon::Retry,
                "Try again",
                false,
                true,
            );
            if retry.clicked() {
                actions.push(UiAction::RetryStream);
            }
        } else {
            let try_rect = Rect::from_min_size(
                pos2(x, transport_y + (primary_size - 36.0) * 0.5),
                vec2(try_again_width, 36.0),
            );
            let mut try_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(try_rect)
                    .layout(Layout::left_to_right(egui::Align::Center)),
            );
            let retry = button(
                &mut try_ui,
                tokens,
                "Try again",
                Some(Icon::Retry),
                ButtonKind::Primary,
                false,
                true,
                try_again_width,
            );
            if retry.clicked() {
                actions.push(UiAction::RetryStream);
            }
        }
    }

    // Seek row.
    let seek_center_y = center_rect.top() + 64.0;
    let time_w = 42.0;
    let duration_secs = track.map(track_duration_secs).unwrap_or(0);
    let elapsed_value = state.dragging_seek.unwrap_or_else(|| {
        track
            .map(|_| {
                let duration = f64::from(duration_secs);
                if duration > 0.0 {
                    (state_ref.video_progress / duration).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0)
    });
    let seekable =
        interactive && has_track && duration_secs > 0 && !track.is_some_and(track_is_live);
    let seek_step =
        if duration_secs > 0 { (5.0 / f64::from(duration_secs)).clamp(0.005, 0.25) } else { 0.05 };
    let seek_rect = Rect::from_min_size(
        pos2(center_rect.left() + time_w + 6.0, seek_center_y - 2.0),
        vec2((center_rect.width() - time_w * 2.0 - 12.0).max(40.0), 4.0),
    );
    if !seek_fits {
        state.dragging_seek = None;
    } else if is_ad {
        // Ads cannot be seeked or skipped. Show an inert rail and the ad clock.
        painter.rect_filled(seek_rect, CornerRadius::same(2), tokens.surface_alt.to_color32());
        let elapsed = format_time(state_ref.video_progress.max(0.0).floor() as u32);
        painter.text(
            pos2(center_rect.left(), seek_center_y),
            egui::Align2::LEFT_CENTER,
            elapsed,
            egui::FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
        painter.text(
            pos2(center_rect.right(), seek_center_y),
            egui::Align2::RIGHT_CENTER,
            "--:--",
            egui::FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
    } else {
        let seeked = drag_rail(
            ui,
            seek_rect,
            ui.scope_id().with("player-seek"),
            elapsed_value,
            seek_step,
            seekable,
            tokens,
            "Seek",
            &mut state.dragging_seek,
        );
        if let Some(fraction) = seeked.commit_fraction
            && duration_secs > 0
        {
            let seconds = fraction * f64::from(duration_secs);
            actions.push(UiAction::SeekTo(seconds));
        }
        let elapsed_secs = if let Some(fraction) = state.dragging_seek {
            fraction * f64::from(duration_secs)
        } else {
            state_ref.clamped_progress()
        };
        let elapsed_text = format_time(elapsed_secs.max(0.0).floor() as u32);
        let duration_text = if track.is_some_and(track_is_live) {
            "LIVE".to_owned()
        } else if duration_secs > 0 {
            format_time(duration_secs)
        } else {
            "--:--".to_owned()
        };
        painter.text(
            pos2(center_rect.left(), seek_center_y),
            egui::Align2::LEFT_CENTER,
            elapsed_text,
            egui::FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
        painter.text(
            pos2(center_rect.right(), seek_center_y),
            egui::Align2::RIGHT_CENTER,
            duration_text,
            egui::FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
    }

    if compact {
        return actions;
    }

    // --- Right: volume + lyrics/queue --------------------------------
    let controls_y = right_rect.center().y;
    let right_x = right_rect.left();
    let queue_rect =
        Rect::from_center_size(pos2(right_rect.right() - 16.0, controls_y), Vec2::splat(32.0));
    let lyrics_rect =
        Rect::from_center_size(pos2(queue_rect.left() - 20.0, controls_y), Vec2::splat(32.0));
    let mute_rect = Rect::from_center_size(pos2(right_x + 16.0, controls_y), Vec2::splat(32.0));
    let show_speed = width >= 720.0;
    let show_sleep = width >= 860.0;
    let sleep_rect =
        Rect::from_center_size(pos2(lyrics_rect.left() - 20.0, controls_y), Vec2::splat(32.0));
    let speed_center_x =
        if show_sleep { sleep_rect.left() - 20.0 } else { lyrics_rect.left() - 20.0 };
    let speed_rect = Rect::from_center_size(pos2(speed_center_x, controls_y), Vec2::splat(32.0));
    let show_volume_rail = width >= 720.0;
    let rail_left = mute_rect.right() + 4.0;
    let right_of_rail = if show_speed {
        speed_rect.left()
    } else if show_sleep {
        sleep_rect.left()
    } else {
        lyrics_rect.left()
    };
    let rail_right = (right_of_rail - 8.0).max(rail_left + 24.0);
    let volume_rect =
        Rect::from_min_size(pos2(rail_left, controls_y - 2.0), vec2(rail_right - rail_left, 4.0));
    let muted = state_ref.muted;
    let mute = icon_button_at(
        ui,
        mute_rect,
        ui.scope_id().with("player-mute"),
        tokens,
        match state.dragging_volume.unwrap_or(state_ref.volume) {
            _ if muted => Icon::VolumeMute,
            0 => Icon::VolumeMute,
            1..=50 => Icon::VolumeLow,
            _ => Icon::Volume,
        },
        if muted { "Unmute" } else { "Mute" },
        muted,
        true,
    );
    if mute.clicked() {
        actions.push(UiAction::ToggleMute);
    }
    if show_volume_rail {
        let volume_value = f64::from(state.dragging_volume.unwrap_or(state_ref.volume)) / 100.0;
        let mut volume_active = state.dragging_volume.map(|value| f64::from(value) / 100.0);
        let volume_rail = drag_rail(
            ui,
            volume_rect,
            ui.scope_id().with("player-volume"),
            volume_value,
            f64::from(VOLUME_KEY_STEP) / 100.0,
            true,
            tokens,
            "Volume",
            &mut volume_active,
        );
        let percent = |fraction: f64| (fraction * 100.0).round().clamp(0.0, 100.0) as u8;
        let dragged = volume_active.map(percent);
        // Heard while dragging, not only on release.
        let committed = volume_rail.commit_fraction.map(percent);
        let live = dragged.filter(|_| dragged != state.dragging_volume);
        state.dragging_volume = dragged;
        let hit = volume_rect.expand2(vec2(0.0, 12.0));
        let new = committed.or(live).or_else(|| volume::wheel(ui, hit, state_ref.volume));
        if let Some(new) = new {
            actions.push(UiAction::SetVolume(new));
        }
        let shown = new.or(dragged).unwrap_or(state_ref.volume);
        volume::value_hint(ui, volume_rect, shown, dragged.is_some(), tokens);
    }
    if show_speed {
        let speed = clamp_playback_speed(player.speed);
        let label = playback_speed_label(speed);
        let accessible = format!("Playback speed: {label}");
        let enabled = !is_ad && unavailable_reason.is_none();
        let button = speed_button_at(ui, speed_rect, tokens, &label, &accessible, enabled);
        crate::probe_record!(ui.ctx(), "main", "playerbar.speed", button.rect, button.has_focus());
        let keyboard = button.has_focus()
            && ui.input(|input| input.key_pressed(Key::Enter) || input.key_pressed(Key::Space));
        let toggled = button.clicked() || keyboard;
        egui::Popup::menu(&button)
            .open_memory(toggled.then_some(egui::SetOpenCommand::Toggle))
            .show(|ui| speed_menu(ui, tokens, speed, &mut actions));
    }
    if show_sleep {
        if state.sleep.is_some_and(|(until, _)| now >= until) {
            state.sleep = None;
        }
        let chosen = state.sleep.map(|(_, minutes)| minutes);
        let sleep = icon_button_at(
            ui,
            sleep_rect,
            ui.scope_id().with("player-sleep"),
            tokens,
            Icon::Moon,
            "Sleep timer",
            chosen.is_some(),
            true,
        );
        egui::Popup::menu(&sleep.response)
            .show(|ui| sleep_menu(ui, tokens, state, now, &mut actions));
    }
    let lyrics_enabled = has_track && interactive;
    let lyrics = icon_button_at(
        ui,
        lyrics_rect,
        ui.scope_id().with("player-lyrics"),
        tokens,
        Icon::Lyrics,
        "Lyrics",
        false,
        lyrics_enabled,
    );
    if lyrics.clicked()
        && let Some(track) = track
    {
        actions.push(UiAction::Navigate(Route::Lyrics { video_id: track.id.clone() }));
    }
    let queue = icon_button_at(
        ui,
        queue_rect,
        ui.scope_id().with("player-queue"),
        tokens,
        Icon::Queue,
        "Queue",
        false,
        true,
    );
    if queue.clicked() {
        actions.push(UiAction::Navigate(Route::Queue));
    }
    // No timer of its own: the clock and the bar only move when the player
    // reports a new position, and that report already wakes the window.
    actions
}

fn track_duration_secs(track: &Track) -> u32 {
    track.duration_seconds
}

fn track_is_live(track: &Track) -> bool {
    track.is_live
}

/// `detail` as far as it fits `width` whole: with the sample rate, or without
/// it, or not at all. Never cut.
fn quality_line(painter: &egui::Painter, detail: &str, width: f32) -> Option<String> {
    let parts: Vec<&str> = detail.split(" · ").collect();
    let font = egui::FontId::proportional(QUALITY_SIZE);
    (1..=parts.len()).rev().filter(|n| *n >= parts.len().min(2)).find_map(|n| {
        let line = parts[..n].join(" · ");
        let galley = painter.layout_no_wrap(line.clone(), font.clone(), egui::Color32::PLACEHOLDER);
        (galley.size().x <= width).then_some(line)
    })
}

fn track_album_id(track: &Track) -> Option<&str> {
    track
        .album_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| track.album.as_ref().map(|album| album.id.as_str()).filter(|id| !id.is_empty()))
}

pub(crate) fn track_artwork(track: &Track) -> Option<ytm_api::Artwork> {
    let fallback = ytm_api::CoverFallback::new(&track.id, &track.title);
    match track.best_thumbnail() {
        Some(url) => Some(ytm_api::Artwork::url(url, 120, 120).with_fallback(fallback)),
        None => Some(ytm_api::Artwork::fallback(fallback)),
    }
}

fn circle_primary_button(
    ui: &mut Ui,
    rect: Rect,
    tokens: &ThemeTokens,
    icon: Icon,
    label: &str,
    enabled: bool,
) -> crate::widgets::controls::ControlResponse {
    let response = ui.interact(rect, ui.scope_id().with("player-primary"), Sense::click());
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let focused = response.has_focus();
    let painter = ui.painter().clone();
    let radius = rect.width().min(rect.height()) * 0.5;
    let hover = paint::transition(ui, response.id.with("hover"), hovered);
    let fill = if enabled {
        let stops = paint::primary_stops(tokens, hover, pressed);
        paint::gradient_circle(&painter, rect.center(), radius, stops);
        stops[0]
    } else {
        painter.circle_filled(rect.center(), radius, tokens.surface_alt.to_color32());
        painter.circle_stroke(
            rect.center(),
            radius,
            Stroke::new(1.0, tokens.border_strong.to_color32()),
        );
        tokens.surface_alt.to_color32()
    };
    let color = if enabled { tokens.on_accent().to_color32() } else { muted_text(tokens, fill) };
    paint_icon(
        &painter,
        Rect::from_center_size(rect.center(), Vec2::splat(rect.width() * 0.5)),
        icon,
        color,
    );
    if focused {
        paint_focus_ring_radius(&painter, rect, radius.min(250.0) as u8, tokens);
    }
    let response = response.hover_tip(label);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label.to_owned()));
    let keyboard = response.has_focus()
        && ui.input(|input| input.key_pressed(Key::Enter) || input.key_pressed(Key::Space));
    let activated = enabled && (response.clicked() || keyboard);
    crate::widgets::controls::ControlResponse::new(response, activated)
}
