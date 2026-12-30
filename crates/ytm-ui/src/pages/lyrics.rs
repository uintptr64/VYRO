//! Lyrics page: timed highlight with click-to-seek and plain-lyrics fallback.
//!
//! The active line is computed with [`ytm_lyrics::Lyrics::active_index`] — the
//! same pure function `ytm-lyrics` tests — and a line click emits
//! [`UiAction::SeekTo`] from the line's `start_ms`.

use egui::{
    Align, CornerRadius, FontId, Label, RichText, ScrollArea, Sense, Ui, Vec2, WidgetInfo,
    accesskit::Role, vec2,
};
use ytm_api::LyricsLink;
use ytm_lyrics::Lyrics;

use crate::UiAction;
use crate::pages::common::{empty_state, error_state, page_header};
use crate::pages::state::PagesState;
use crate::route::LoadState;
use crate::theme::ThemeTokens;
use crate::widgets::bidi::display_text;
use crate::widgets::icons::Icon;
use crate::widgets::skeleton::Skeleton;
use crate::widgets::style::{
    accent_text, muted_text, paint_focus_ring, selection_fill, text_color,
};

/// Renders the lyrics page.
pub fn show(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    state: &mut PagesState,
    video_id: &str,
    link: &LoadState<Option<LyricsLink>>,
    position_ms: u64,
    track_title: Option<&str>,
) -> Vec<UiAction> {
    let mut actions = Vec::new();
    let subtitle = track_title.map(str::to_owned).or_else(|| match link {
        LoadState::Ready(Some(link)) => link.title.clone(),
        _ => None,
    });
    page_header(ui, tokens, "Lyrics", subtitle.as_deref());
    ui.add_space(8.0);
    match link {
        LoadState::Idle | LoadState::Loading => {
            loading_lyrics(ui, tokens);
        }
        LoadState::Failed(error) => {
            actions.extend(error_state(ui, tokens, "lyrics", error));
        }
        LoadState::Ready(None) => {
            actions.extend(empty_state(
                ui,
                tokens,
                Icon::Lyrics,
                "No lyrics available",
                "This track doesn't have lyrics on YouTube Music.",
                None,
            ));
        }
        LoadState::Ready(Some(link)) => {
            if state.lyrics_for(video_id).is_none() {
                loading_lyrics(ui, tokens);
                if let Some(title) = &link.title {
                    ui.label(
                        RichText::new(display_text(title).as_ref())
                            .size(13.0)
                            .color(muted_text(tokens, tokens.background.to_color32())),
                    );
                }
            } else {
                let last_active = state.lyrics_last_active.clone();
                let follow = state.lyrics_follow;
                if let Some(lyrics) = state.lyrics_for(video_id) {
                    let (doc_actions, next_active, next_follow) = show_document_with_follow(
                        ui,
                        tokens,
                        lyrics,
                        position_ms,
                        &last_active,
                        follow,
                    );
                    actions.extend(doc_actions);
                    state.lyrics_last_active = next_active;
                    state.lyrics_follow = next_follow;
                }
            }
        }
    }
    actions
}

/// Renders a `ytm-lyrics` document directly (used by the page and available to
/// the shell if it wants a standalone lyrics panel).
pub fn show_document(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    lyrics: &Lyrics,
    position_ms: u64,
    last_active: &Option<(String, usize)>,
) -> (Vec<UiAction>, Option<(String, usize)>) {
    let (actions, next, _) =
        show_document_with_follow(ui, tokens, lyrics, position_ms, last_active, true);
    (actions, next)
}

fn show_document_with_follow(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    lyrics: &Lyrics,
    position_ms: u64,
    last_active: &Option<(String, usize)>,
    follow: bool,
) -> (Vec<UiAction>, Option<(String, usize)>, bool) {
    let mut scroll_offset = None;
    let (actions, next, next_follow) = show_document_inner(
        ui,
        tokens,
        lyrics,
        position_ms,
        last_active,
        follow,
        &mut scroll_offset,
    );
    (actions, next, next_follow)
}

#[cfg(test)]
fn show_document_with_scroll(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    lyrics: &Lyrics,
    position_ms: u64,
    last_active: &Option<(String, usize)>,
    scroll_offset: &mut Option<f32>,
) -> (Vec<UiAction>, Option<(String, usize)>) {
    let (actions, next, _) =
        show_document_inner(ui, tokens, lyrics, position_ms, last_active, true, scroll_offset);
    (actions, next)
}

#[allow(clippy::too_many_arguments)]
fn show_document_inner(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    lyrics: &Lyrics,
    position_ms: u64,
    last_active: &Option<(String, usize)>,
    follow: bool,
    scroll_offset: &mut Option<f32>,
) -> (Vec<UiAction>, Option<(String, usize)>, bool) {
    let mut actions = Vec::new();
    let mut follow = follow;
    let bg = tokens.background.to_color32();
    let video_id = lyrics.video_id().to_owned();
    match lyrics {
        Lyrics::Timed(timed) => {
            if timed.lines.is_empty() {
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::Lyrics,
                    "No lyrics for this track",
                    "There are no timed lyrics for this song.",
                    None,
                ));
                return (actions, None, follow);
            }
            let active = lyrics.active_index(position_ms);
            let manual_scroll = ui.input(|input| {
                input.smooth_scroll_delta.y.abs() > 0.1
                    || input
                        .raw
                        .events
                        .iter()
                        .any(|event| matches!(event, egui::Event::MouseWheel { .. }))
            });
            let mut just_resumed = false;
            if manual_scroll && follow {
                follow = false;
            }
            if !follow {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Auto-scroll paused")
                            .size(13.0)
                            .color(muted_text(tokens, bg)),
                    );
                    let resume = crate::widgets::controls::button(
                        ui,
                        tokens,
                        "Follow lyrics",
                        None,
                        crate::widgets::controls::ButtonKind::Secondary,
                        false,
                        true,
                        108.0,
                    );
                    if resume.clicked() {
                        follow = true;
                        just_resumed = true;
                    }
                });
                ui.add_space(4.0);
            }
            let changed = just_resumed
                || active.is_some_and(|index| {
                    last_active.as_ref().is_none_or(|(id, prev)| id != &video_id || *prev != index)
                });
            if let Some(source) = timed.source.as_deref() {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(display_text(source).as_ref())
                            .size(13.0)
                            .color(muted_text(tokens, bg)),
                    );
                });
                ui.add_space(6.0);
            }
            let width = ui.available_width().min(660.0);
            let mut active_rect = None;
            let output = ScrollArea::vertical()
                .id_salt("lyrics-timed-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(width);
                        ui.add_space(8.0);
                        for (index, line) in timed.lines.iter().enumerate() {
                            let is_active = active == Some(index);
                            let rect = timed_line(
                                ui,
                                tokens,
                                &line.text,
                                is_active,
                                Some(line.start_ms),
                                &mut actions,
                            );
                            if is_active {
                                active_rect = Some(rect);
                            }
                            ui.add_space(4.0);
                        }
                        ui.add_space(16.0);
                    });
                    if changed
                        && follow
                        && !manual_scroll
                        && let Some(rect) = active_rect
                    {
                        ui.scroll_to_rect(rect, Some(Align::Center));
                    }
                });
            *scroll_offset = Some(output.state.unclamped_offset().y);
            let next = active.map(|index| (video_id, index));
            (actions, next, follow)
        }
        Lyrics::Plain(plain) => {
            if plain.is_empty() {
                actions.extend(empty_state(
                    ui,
                    tokens,
                    Icon::Lyrics,
                    "No lyrics for this track",
                    "There are no lyrics for this song.",
                    None,
                ));
                return (actions, None, follow);
            }
            if let Some(source) = plain.source.as_deref() {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(display_text(source).as_ref())
                            .size(13.0)
                            .color(muted_text(tokens, bg)),
                    );
                });
                ui.add_space(6.0);
            }
            let width = ui.available_width().min(660.0);
            ScrollArea::vertical().id_salt("lyrics-plain-scroll").auto_shrink([false, false]).show(
                ui,
                |ui| {
                    ui.vertical_centered(|ui| {
                        ui.set_max_width(width);
                        ui.add_space(8.0);
                        for line in &plain.lines {
                            if line.trim().is_empty() {
                                ui.add_space(8.0);
                                continue;
                            }
                            ui.add(
                                Label::new(
                                    RichText::new(display_text(line).as_ref())
                                        .size(19.0)
                                        .color(text_color(tokens, bg)),
                                )
                                .wrap(),
                            );
                            ui.add_space(10.0);
                        }
                        ui.add_space(16.0);
                    });
                },
            );
            (actions, None, follow)
        }
    }
}

fn timed_line(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    text: &str,
    active: bool,
    start_ms: Option<u64>,
    actions: &mut Vec<UiAction>,
) -> egui::Rect {
    let bg = tokens.background.to_color32();
    let active_bg = selection_fill(tokens, bg);
    let width = ui.available_width();
    let font = FontId::proportional(if active { 23.0 } else { 19.0 });
    let color = if active { accent_text(tokens, active_bg) } else { text_color(tokens, bg) };
    let shown_text = display_text(text);
    let wrap_width = (width - 24.0).max(40.0);
    let galley = ui.painter().layout(shown_text.clone().into_owned(), font, color, wrap_width);
    let height = galley.size().y + 20.0;
    let sense = if start_ms.is_some() { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    let focused = response.has_focus();
    let hovered = response.hovered();
    let pressed = start_ms.is_some() && response.is_pointer_button_down_on();
    let painter = ui.painter().clone();
    if active {
        painter.rect_filled(rect, CornerRadius::same(10), active_bg);
        crate::widgets::paint::gradient_rect(
            &painter,
            rect,
            10.0,
            crate::widgets::paint::selected_stops(tokens),
        );
    } else if pressed {
        painter.rect_filled(
            rect,
            CornerRadius::same(10),
            selection_fill(tokens, tokens.surface_alt.to_color32()),
        );
    } else if hovered && start_ms.is_some() {
        painter.rect_filled(rect, CornerRadius::same(10), tokens.surface_alt.to_color32());
    }
    let text_pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, color);
    if focused {
        paint_focus_ring(&painter, rect, tokens);
    }
    if let Some(start_ms) = start_ms {
        let keyboard = focused
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            });
        if response.clicked() || keyboard {
            actions.push(UiAction::SeekTo(start_ms as f64 / 1000.0));
        }
        let label = format!("Seek to line: {}", shown_text.as_ref());
        response.widget_info(|| WidgetInfo::selected(Role::Button, true, active, label.clone()));
    }
    rect
}

fn loading_lyrics(ui: &mut Ui, tokens: &ThemeTokens) {
    let sk = Skeleton::begin(ui, tokens, "lyrics");
    let width = ui.available_width().min(660.0);
    ScrollArea::vertical().id_salt("lyrics-loading-scroll").auto_shrink([false, false]).show(
        ui,
        |ui| {
            ui.vertical_centered(|ui| {
                ui.set_max_width(width);
                ui.add_space(12.0);
                let widths = [0.72, 0.55, 0.84, 0.62, 0.78, 0.48, 0.68];
                for (index, fraction) in widths.into_iter().enumerate() {
                    let height = if index == 3 { 22.0 } else { 16.0 };
                    sk.block(ui, Vec2::new(width * fraction, height), 6);
                    ui.add_space(26.0);
                }
                sk.block(ui, Vec2::new(140.0, 12.0), 6);
            });
        },
    );
}

/// Standalone loading skeleton for the lyrics page (kept for symmetry with other
/// page loaders and used by tests).
pub fn show_loading_skeleton(ui: &mut Ui, tokens: &ThemeTokens) {
    loading_lyrics(ui, tokens);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_lyrics::{LyricLine, Lyrics, TimedLyrics};

    #[test]
    fn f207_timed_lyrics_auto_scroll_brings_the_active_line_into_view() {
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::dark();
        let lines: Vec<LyricLine> = (0..60)
            .map(|index| LyricLine {
                text: format!("line {index:02}"),
                start_ms: index as u64 * 1000,
                end_ms: (index as u64 + 1) * 1000,
            })
            .collect();
        let lyrics =
            Lyrics::Timed(TimedLyrics { video_id: "lyrics-scroll".into(), source: None, lines });
        let mut last_active: Option<(String, usize)> = None;
        let mut max_scroll = 0.0_f32;
        for frame in 0..40 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(500.0, 240.0),
                )),
                time: Some(frame as f64 / 60.0),
                ..Default::default()
            };
            let mut next = None;
            let mut offset = None;
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let (_, active) = show_document_with_scroll(
                        ui,
                        &tokens,
                        &lyrics,
                        59_500,
                        &last_active,
                        &mut offset,
                    );
                    next = active;
                });
            });
            out.textures_delta.clear();
            last_active = next;
            max_scroll = max_scroll.max(offset.unwrap_or(0.0));
            if max_scroll > 1000.0 {
                break;
            }
        }
        assert!(
            max_scroll > 1000.0,
            "auto-scroll never moved the lyrics viewport (max offset {max_scroll})"
        );
    }
    #[allow(clippy::too_many_arguments)]
    fn run_lyrics_step(
        ctx: &egui::Context,
        tokens: &ThemeTokens,
        lyrics: &Lyrics,
        position_ms: u64,
        events: Vec<egui::Event>,
        last_active: &mut Option<(String, usize)>,
        follow: &mut bool,
        offset: &mut Option<f32>,
        tick: &mut f64,
    ) -> Vec<(String, egui::Rect)> {
        *tick += 0.016;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(500.0, 240.0),
            )),
            time: Some(*tick),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (_, next, next_follow) = show_document_inner(
                    ui,
                    tokens,
                    lyrics,
                    position_ms,
                    last_active,
                    *follow,
                    offset,
                );
                *last_active = next;
                *follow = next_follow;
            });
        });
        let nodes: Vec<(String, egui::Rect)> = out
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| {
                        let label = node.label()?.to_owned();
                        let bounds = node.bounds()?;
                        Some((
                            label,
                            egui::Rect::from_min_max(
                                egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                                egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                            ),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.textures_delta.clear();
        nodes
    }

    #[test]
    fn manual_scroll_pauses_auto_scroll_until_follow_is_clicked() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let tokens = ThemeTokens::dark();
        let lines: Vec<LyricLine> = (0..80)
            .map(|index| LyricLine {
                text: format!("lyric line {index:02}"),
                start_ms: index as u64 * 1000,
                end_ms: (index as u64 + 1) * 1000,
            })
            .collect();
        let lyrics =
            Lyrics::Timed(TimedLyrics { video_id: "lyrics-pause".into(), source: None, lines });
        let mut last_active: Option<(String, usize)> = None;
        let mut follow = true;
        let mut offset: Option<f32> = None;
        let mut tick = 0.0_f64;
        macro_rules! step {
            ($events:expr, $pos:expr, $tick:expr $(,)?) => {
                run_lyrics_step(
                    &ctx,
                    &tokens,
                    &lyrics,
                    $pos,
                    $events,
                    &mut last_active,
                    &mut follow,
                    &mut offset,
                    $tick,
                )
            };
        }
        // Settle at line 0.
        for _ in 0..6 {
            let _ = step!(vec![], 0, &mut tick);
        }
        let offset0 = offset.unwrap_or(0.0);
        // Automatic follow moves to line 30.
        for _ in 0..12 {
            let _ = step!(vec![], 30_000, &mut tick);
        }
        let offset30 = offset.unwrap_or(0.0);
        assert!(offset30 > offset0 + 200.0, "auto-scroll did not move: {offset0} -> {offset30}");
        assert!(follow);
        // Manual wheel scroll pauses following.
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 180.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        };
        let _ = step!(
            vec![egui::Event::PointerMoved(egui::pos2(250.0, 180.0)), wheel],
            30_000,
            &mut tick,
        );
        assert!(!follow, "manual scroll should pause follow");
        for _ in 0..8 {
            let _ = step!(vec![], 30_000, &mut tick);
        }
        let offset_manual = offset.unwrap_or(0.0);
        let nodes = step!(vec![], 30_000, &mut tick);
        assert!(nodes.iter().any(|(label, _)| label == "Follow lyrics"), "resume button missing");
        // Playback moves on, but the paused viewport must stay put.
        for _ in 0..10 {
            let _ = step!(vec![], 65_000, &mut tick);
        }
        let offset_paused = offset.unwrap_or(0.0);
        assert!(!follow);
        assert!(
            (offset_paused - offset_manual).abs() < 12.0,
            "paused lyrics scrolled unexpectedly: {offset_manual} -> {offset_paused}"
        );
        // Clicking Follow lyrics resumes and scrolls to the active line.
        let nodes = step!(vec![], 65_000, &mut tick);
        let pos = nodes
            .iter()
            .find(|(label, _)| label == "Follow lyrics")
            .map(|(_, rect)| rect.center())
            .expect("Follow lyrics button");
        let press = |pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = step!(vec![egui::Event::PointerMoved(pos), press(true)], 65_000, &mut tick,);
        let _ = step!(vec![press(false)], 65_000, &mut tick);
        assert!(follow, "Follow lyrics should resume auto-scroll");
        for _ in 0..15 {
            let _ = step!(vec![], 65_000, &mut tick);
        }
        let offset_resumed = offset.unwrap_or(0.0);
        assert!(
            offset_resumed > offset_paused + 200.0,
            "resumed lyrics did not scroll to the active line: {offset_paused} -> {offset_resumed}"
        );
    }
}
