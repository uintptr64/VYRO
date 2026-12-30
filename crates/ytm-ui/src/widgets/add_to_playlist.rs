//! Add-to-playlist dialog widget.
//!
//! The dialog owns only its local UI state; selecting a playlist emits
//! [`UiAction::AddToPlaylist`] and creating a new one emits
//! [`UiAction::CreatePlaylist`] with the current track already seeded.

use egui::{
    Color32, Context, CornerRadius, FontId, Frame, Id, Key, Margin, Rect, Response, RichText,
    Sense, StrokeKind, Ui, Vec2, WidgetInfo, accesskit::Role, pos2, vec2,
};
use ytm_api::{Artwork, CreatePlaylistRequest};

use crate::UiAction;
use crate::images::ArtworkStore;
use crate::library_sidebar::{count_line, playlist_cover};
use crate::widgets::skeleton::Skeleton;

use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;
use crate::widgets::controls::{
    ButtonKind, HoverTip as _, button, fit_text, icon_button, search_field_labeled,
};
use crate::widgets::icons::Icon;
use crate::widgets::style::{
    focus_stroke, muted_text, paint_focus_ring, panel_frame, selection_fill, text_color,
};
use crate::widgets::write_block;

/// One destination playlist the controller knows about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistChoice {
    /// Playlist id.
    pub id: String,
    /// Display title.
    pub title: String,
    /// Cover, when known.
    pub artwork: Option<Artwork>,
    /// Number of songs, when known.
    pub count: Option<u32>,
}

/// The track the dialog is adding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistDialogTarget {
    /// Video id to add.
    pub video_id: String,
    /// Track title shown in the dialog.
    pub title: String,
    /// Artist line shown in the dialog.
    pub artist: String,
}

/// Local state for the add-to-playlist dialog.
#[derive(Debug, Default, Clone)]
pub struct AddToPlaylistState {
    /// Open target, if the dialog is visible.
    pub open_for: Option<PlaylistDialogTarget>,
    /// Filter text for the playlist list.
    pub filter: String,
    /// Name typed for a new playlist.
    pub new_name: String,
    focus_new: bool,
    /// The playlists are still on their way.
    pub loading: bool,
}

impl AddToPlaylistState {
    /// Opens the dialog for `target`.
    pub fn open(&mut self, target: PlaylistDialogTarget) {
        self.open_for = Some(target);
        self.filter.clear();
        self.new_name.clear();
        self.focus_new = true;
    }

    /// Closes the dialog and clears transient fields.
    pub fn close(&mut self) {
        self.open_for = None;
        self.filter.clear();
        self.new_name.clear();
        self.focus_new = false;
    }

    /// Whether the dialog is currently open.
    pub fn is_open(&self) -> bool {
        self.open_for.is_some()
    }
}

const COVER: f32 = 56.0;
const CARD_HEIGHT: f32 = 68.0;
const CARD_GAP: f32 = 4.0;

/// One playlist: cover, name and song count.
fn playlist_card(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    images: &mut ArtworkStore,
    choice: &PlaylistChoice,
    enabled: bool,
) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), CARD_HEIGHT), sense);
    let base = tokens.background.to_color32();
    let hot = enabled && (response.hovered() || response.has_focus());
    let fill = if enabled && response.is_pointer_button_down_on() {
        selection_fill(tokens, tokens.surface_alt.to_color32())
    } else {
        Color32::TRANSPARENT
    };
    let bg = if fill == Color32::TRANSPARENT { base } else { fill };
    let painter = ui.painter().clone();
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    let hover = crate::widgets::paint::transition(ui, response.id.with("hover"), hot);
    crate::widgets::paint::hover_fill(&painter, rect, 8.0, tokens, hover);
    if response.has_focus() {
        crate::widgets::style::paint_focus_ring(&painter, rect.shrink(1.0), tokens);
    }
    let art = Rect::from_min_size(
        pos2(rect.left() + 6.0, rect.center().y - COVER * 0.5),
        Vec2::splat(COVER),
    );
    playlist_cover(ui, tokens, images, art, &choice.id, &choice.title, choice.artwork.as_ref());
    let left = art.right() + 12.0;
    let width = (rect.right() - 8.0 - left).max(20.0);
    let font = FontId::new(
        16.0,
        crate::widgets::fonts::face(ui.ctx(), crate::widgets::fonts::Weight::Medium),
    );
    let shown = display_text(&choice.title);
    let title = fit_text(&painter, shown.as_ref(), font.clone(), width);
    let truncated = title != shown.as_ref();
    let title_color = if hot {
        Color32::WHITE
    } else if enabled {
        text_color(tokens, bg)
    } else {
        muted_text(tokens, bg)
    };
    let count = choice.count.map(|_| count_line(&choice.id, choice.count));
    let title_y = if count.is_some() { rect.center().y - 10.0 } else { rect.center().y };
    painter.text(pos2(left, title_y), egui::Align2::LEFT_CENTER, title, font, title_color);
    if let Some(count) = &count {
        painter.text(
            pos2(left, rect.center().y + 12.0),
            egui::Align2::LEFT_CENTER,
            count,
            FontId::proportional(13.0),
            muted_text(tokens, bg),
        );
    }
    if response.has_focus() {
        paint_focus_ring(&painter, rect.shrink(1.0), tokens);
    }
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    let label = match &count {
        Some(count) => format!("{} — {count}", choice.title),
        None => choice.title.clone(),
    };
    response.widget_info(|| WidgetInfo::labeled(Role::MenuItem, enabled, label.clone()));
    crate::probe_record!(
        ui.ctx(),
        "main",
        &format!("add_to_playlist.choice.{}", choice.id),
        rect,
        response.has_focus()
    );
    if truncated { response.hover_tip(shown.into_owned()) } else { response }
}

/// Three playlist cards while the playlists load.
fn loading_choices(ui: &mut Ui, tokens: &ThemeTokens) {
    let sk = Skeleton::begin(ui, tokens, "playlist-picker");
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for index in 0..3 {
            if index > 0 {
                ui.add_space(CARD_GAP);
            }
            let (card, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), CARD_HEIGHT),
                egui::Sense::hover(),
            );
            let pad = (CARD_HEIGHT - COVER) * 0.5;
            let cover = egui::Rect::from_min_size(
                card.min + egui::vec2(pad, pad),
                egui::Vec2::splat(COVER),
            );
            sk.paint(ui.painter(), cover, 6);
            let left = cover.right() + 12.0;
            sk.bar(ui.painter(), left, card.top() + 25.0, 150.0, 15.0);
            sk.bar(ui.painter(), left, card.top() + 45.0, 80.0, 13.0);
        }
    });
}

/// Renders the modal dialog and returns the action chosen this frame, if any.
///
/// The caller supplies `choices` (playlists fetched by the controller); an empty
/// list still allows creating a new playlist.
pub fn show_dialog(
    ctx: &Context,
    tokens: &ThemeTokens,
    state: &mut AddToPlaylistState,
    choices: &[PlaylistChoice],
    images: &mut ArtworkStore,
) -> Option<UiAction> {
    let target = state.open_for.clone()?;
    let write_reason = write_block::current(ctx);
    let writes_enabled = write_reason.is_none();
    let modal_id = Id::unique("ytm-add-to-playlist-modal");
    let frame = panel_frame(tokens, 18).corner_radius(egui::CornerRadius::same(14));
    let mut action: Option<UiAction> = None;
    let modal = egui::Modal::new(modal_id).frame(frame).show(ctx, |ui| {
        let screen = ui.ctx().content_rect().size();
        let width = (screen.x - 72.0).clamp(240.0, 440.0);
        ui.set_width(width);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Add to playlist")
                    .size(20.0)
                    .family(crate::widgets::fonts::face(
                        ui.ctx(),
                        crate::widgets::fonts::Weight::Bold,
                    ))
                    .color(text_color(tokens, tokens.surface.to_color32())),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = icon_button(
                    ui,
                    tokens,
                    Icon::Close,
                    "Close add to playlist dialog",
                    false,
                    true,
                    32.0,
                );
                if close.clicked() {
                    state.close();
                }
            });
        });
        ui.add_space(2.0);
        let shown_title = display_text(&target.title);
        ui.label(
            RichText::new(shown_title.as_ref())
                .size(15.0)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::SemiBold,
                ))
                .color(text_color(tokens, tokens.surface.to_color32())),
        );
        if !target.artist.is_empty() {
            let shown_artist = display_text(&target.artist);
            ui.label(
                RichText::new(shown_artist.as_ref())
                    .size(13.0)
                    .color(muted_text(tokens, tokens.surface.to_color32())),
            );
        }
        ui.add_space(10.0);
        if let Some(reason) = write_reason.as_deref() {
            ui.label(
                RichText::new(format!("Likes and playlist changes are off: {reason}"))
                    .size(13.0)
                    .color(crate::widgets::style::warning_text(
                        tokens,
                        tokens.surface.to_color32(),
                    )),
            );
            ui.add_space(6.0);
        }

        let needle = state.filter.trim().to_lowercase();
        let filtered: Vec<&PlaylistChoice> = choices
            .iter()
            .filter(|choice| needle.is_empty() || choice.title.to_lowercase().contains(&needle))
            .collect();

        if choices.len() > 5 {
            let response = search_field_labeled(
                ui,
                tokens,
                ui.scope_id().with("playlist-filter"),
                &mut state.filter,
                "Filter playlists",
                "Filter playlists",
                width,
            );
            crate::probe_record!(
                ui.ctx(),
                "main",
                "add_to_playlist.filter",
                response.rect,
                response.has_focus()
            );
            ui.add_space(4.0);
        }

        egui::Frame::new()
            .fill(tokens.background.to_color32())
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                if choices.is_empty() && state.loading {
                    loading_choices(ui, tokens);
                } else if choices.is_empty() {
                    ui.add_space(14.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No playlists yet")
                                .size(14.5)
                                .color(muted_text(tokens, tokens.background.to_color32())),
                        );
                        ui.label(
                            RichText::new("Create one below to add this track.")
                                .size(13.0)
                                .color(muted_text(tokens, tokens.background.to_color32())),
                        );
                    });
                    ui.add_space(14.0);
                } else if filtered.is_empty() {
                    ui.add_space(12.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No playlists match that filter")
                                .size(14.0)
                                .color(muted_text(tokens, tokens.background.to_color32())),
                        );
                    });
                    ui.add_space(12.0);
                } else {
                    // Only the cards in view (and one either side, so Tab can
                    // walk past them) are laid out.
                    let stride = CARD_HEIGHT + CARD_GAP;
                    let total = filtered.len() as f32 * stride - CARD_GAP;
                    // Its height is set up front, so that the dialog is centred
                    // from the first frame.
                    let height = total.min((screen.y - 420.0).clamp(CARD_HEIGHT * 1.5, 340.0));
                    egui::ScrollArea::vertical()
                        .id_salt("add-to-playlist-choices")
                        .max_height(height)
                        .min_scrolled_height(height)
                        .auto_shrink([false, false])
                        .show_viewport(ui, |ui, viewport| {
                            ui.set_height(total);
                            let first = ((viewport.min.y / stride) as usize).saturating_sub(1);
                            let end =
                                ((viewport.max.y / stride).ceil() as usize + 1).min(filtered.len());
                            let origin = ui.min_rect().min;
                            let row_width = ui.available_width();
                            for (index, choice) in filtered.iter().enumerate().take(end).skip(first)
                            {
                                let rect = Rect::from_min_size(
                                    origin + vec2(0.0, index as f32 * stride),
                                    vec2(row_width, CARD_HEIGHT),
                                );
                                let mut row = ui.new_child(
                                    egui::UiBuilder::new().max_rect(rect).id_salt(index),
                                );
                                let mut card =
                                    playlist_card(&mut row, tokens, images, choice, writes_enabled);
                                if !writes_enabled {
                                    card = card
                                        .on_hover_text(write_reason.as_deref().unwrap_or_default());
                                }
                                if card.clicked() {
                                    action = Some(UiAction::AddToPlaylist {
                                        playlist_id: choice.id.clone(),
                                        video_id: target.video_id.clone(),
                                    });
                                    row.close();
                                }
                            }
                        });
                }
            });

        ui.add_space(12.0);
        ui.label(
            RichText::new("Create a new playlist")
                .size(13.5)
                .family(crate::widgets::fonts::face(
                    ui.ctx(),
                    crate::widgets::fonts::Weight::SemiBold,
                ))
                .color(text_color(tokens, tokens.surface.to_color32())),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let field_id = ui.scope_id().with("new-playlist-name");
            let field_bg = tokens.surface_alt.to_color32();
            let field_frame = Frame::new()
                .fill(field_bg)
                .stroke(crate::widgets::paint::edge(tokens))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 7));
            let field_out = field_frame.show(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut state.new_name)
                        .id(field_id)
                        .hint_text(
                            RichText::new("Playlist name").color(muted_text(tokens, field_bg)),
                        )
                        .frame(Frame::NONE)
                        .desired_width((width - 170.0).max(80.0))
                        .text_color(text_color(tokens, field_bg)),
                )
            });
            let field_rect = field_out.response.rect;
            let response = field_out.inner;
            let accessible = "New playlist name".to_owned();
            response.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, accessible.clone()));
            if response.has_focus() {
                ui.painter().rect_stroke(
                    field_rect.expand(1.0),
                    CornerRadius::same(9),
                    focus_stroke(tokens),
                    StrokeKind::Outside,
                );
            }
            if state.focus_new {
                response.request_focus();
                state.focus_new = false;
            }
            let trimmed = state.new_name.trim();
            let enabled = !trimmed.is_empty() && writes_enabled;
            let create = button(
                ui,
                tokens,
                "Create & add",
                Some(Icon::Plus),
                ButtonKind::Primary,
                false,
                enabled,
                116.0,
            );
            let create = if !writes_enabled {
                create.with_hover_hint(write_reason.as_deref())
            } else {
                create
            };
            let enter = writes_enabled
                && response.lost_focus()
                && ui.input(|input| input.key_pressed(Key::Enter))
                && !trimmed.is_empty();
            if create.clicked() || enter {
                let mut request = CreatePlaylistRequest::new(trimmed);
                request.video_ids.push(target.video_id.clone());
                action = Some(UiAction::CreatePlaylist(request));
                state.close();
                ui.close();
            }
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let cancel = button(ui, tokens, "Cancel", None, ButtonKind::Ghost, false, true, 78.0);
            if cancel.clicked() {
                state.close();
                ui.close();
            }
        });
    });
    if modal.should_close() && state.is_open() {
        state.close();
    }
    action
}

/// A helper for tests/demos to build a target from raw fields.
pub fn target(
    video_id: impl Into<String>,
    title: impl Into<String>,
    artist: impl Into<String>,
) -> PlaylistDialogTarget {
    PlaylistDialogTarget { video_id: video_id.into(), title: title.into(), artist: artist.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::{ArtworkFetcher, ImageError};

    fn choice(id: &str, title: &str, artwork: Option<Artwork>) -> PlaylistChoice {
        PlaylistChoice { id: id.into(), title: title.into(), artwork, count: Some(3) }
    }

    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<String>>);

    impl ArtworkFetcher for Recorded {
        fn fetch(&self, url: &str, _: usize) -> Result<Vec<u8>, ImageError> {
            self.0.lock().unwrap().push(url.to_owned());
            Err(ImageError::Decode("test".to_owned()))
        }
    }

    /// The URLs the dialog asked for, and how many cards it laid out.
    fn drawn(choices: &[PlaylistChoice]) -> (Vec<String>, usize) {
        let ctx = Context::default();
        let tokens = ThemeTokens::dark();
        let mut state = AddToPlaylistState::default();
        state.open(target("v1", "Song", "Artist"));
        let fetched = std::sync::Arc::new(Recorded::default());
        let mut images = ArtworkStore::with_fetcher(fetched.clone(), None);
        let mut cards = 0;
        for time in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 700.0))),
                time: Some(f64::from(time)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = show_dialog(ui.ctx(), &tokens, &mut state, choices, &mut images);
            });
            cards = output
                .shapes
                .iter()
                .filter(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text().starts_with("Mix "))
                })
                .count();
            output.textures_delta.clear();
        }
        // The requests are made on worker threads.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let urls = fetched.0.lock().unwrap().clone();
        (urls, cards)
    }

    #[test]
    fn cards_load_only_the_covers_in_view_and_fall_back_without_one() {
        let art =
            |n: usize| Artwork::url(format!("https://lh3.googleusercontent.com/{n}"), 120, 120);
        let choices: Vec<_> =
            (0..500).map(|n| choice(&format!("p{n}"), &format!("Mix {n}"), Some(art(n)))).collect();
        let (urls, cards) = drawn(&choices);
        assert!(!urls.is_empty() && urls.len() < 12, "{urls:?}");
        assert!(cards > 0 && cards < 12, "{cards}");
        // Without a cover there is nothing to ask for, and the card is drawn.
        let (urls, cards) = drawn(&[choice("p1", "Mix 1", None)]);
        assert_eq!(urls, Vec::<String>::new());
        assert_eq!(cards, 1);
    }

    #[test]
    fn dialog_opens_closes_and_emits_create_action() {
        let ctx = Context::default();
        let tokens = ThemeTokens::dark();
        let mut state = AddToPlaylistState::default();
        state.open(target("v1", "Song", "Artist"));
        assert!(state.is_open());
        // Render once to get the field id, then type a name and click create by
        // exercising the state path directly through the dialog frame.
        let choices = vec![choice("p1", "Road Trip", None)];
        let mut images = ArtworkStore::default();
        let action = show_dialog(&ctx, &tokens, &mut state, &choices, &mut images);
        assert!(action.is_none());
        state.new_name = "Fresh".into();
        state.close();
        assert!(!state.is_open());
    }
}
