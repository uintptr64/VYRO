//! The Changelog window (spec §26.6): a 36 px title bar plus rendered markdown notes.

use egui::{Align, CornerRadius, Layout, Pos2, RichText, ScrollArea, Sense, Ui, Vec2};

use super::components::{self, Icon};
use super::model::{ChangelogBlock, ChangelogView, parse_changelog_markdown};
use crate::theme::ThemeTokens;
use crate::widgets::bidi::{display_text, sanitize_text};

/// Actions emitted by the changelog window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangelogAction {
    /// Close the window; the app sets `metadata.appVersion` to the running version
    /// (F057).
    Close,
    /// Open an external link from the release notes.
    OpenUrl(String),
}

/// Renders the complete Changelog window into `ui`.
pub fn show_changelog(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &ChangelogView,
) -> Vec<ChangelogAction> {
    components::install_system_fallback_fonts(ui.ctx());
    components::fill_background(ui, tokens);
    let mut actions = Vec::new();
    let width = ui.available_width();
    let (title_rect, _) = ui.allocate_exact_size(
        Vec2::new(width, components::TITLE_BAR_HEIGHT),
        Sense::click_and_drag(),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new().max_rect(title_rect).layout(Layout::left_to_right(Align::Center)),
    );
    if components::window_title_bar(
        &mut child,
        tokens,
        components::TitleBarOptions {
            title: "Changelog",
            icon: Some(Icon::Info),
            show_close: true,
            drag: true,
        },
    ) == components::TitleBarEvent::Close
    {
        actions.push(ChangelogAction::Close);
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        actions.push(ChangelogAction::Close);
    }
    let body = egui::Rect::from_min_max(
        Pos2::new(ui.max_rect().left(), title_rect.bottom()),
        ui.max_rect().max,
    );
    let mut body_ui =
        ui.new_child(egui::UiBuilder::new().max_rect(body.shrink2(Vec2::new(16.0, 12.0))));
    ScrollArea::vertical().id_salt("changelog-scroll").auto_shrink([false, false]).show(
        &mut body_ui,
        |ui| {
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("What's new in Vyro")
                        .size(25.0)
                        .family(crate::widgets::fonts::face(
                            ui.ctx(),
                            crate::widgets::fonts::Weight::Bold,
                        ))
                        .color(tokens.text.to_color32()),
                );
                ui.add_space(6.0);
            });
            if !view.version.is_empty() {
                ui.label(
                    RichText::new(display_text(&view.version).as_ref())
                        .size(19.0)
                        .family(crate::widgets::fonts::face(
                            ui.ctx(),
                            crate::widgets::fonts::Weight::Bold,
                        ))
                        .color(tokens.text.to_color32()),
                );
                ui.add_space(4.0);
                components::divider(ui, tokens);
                ui.add_space(8.0);
            }
            for block in parse_changelog_markdown(&view.notes) {
                match block {
                    ChangelogBlock::Heading(text) => {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(display_text(&plain_inline(&text)).into_owned())
                                .size(21.0)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::Bold,
                                ))
                                .color(tokens.text.to_color32()),
                        );
                        ui.add_space(2.0);
                    }
                    ChangelogBlock::Subheading(text) => {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(display_text(&plain_inline(&text)).into_owned())
                                .size(17.0)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::SemiBold,
                                ))
                                .color(tokens.text.to_color32()),
                        );
                        ui.add_space(2.0);
                    }
                    ChangelogBlock::Paragraph(text) => {
                        inline_line(ui, tokens, &text, &mut actions);
                        ui.add_space(6.0);
                    }
                    ChangelogBlock::Bullet(text) => {
                        ui.horizontal_top(|ui| {
                            ui.label(RichText::new("•").size(14.5).color(tokens.text.to_color32()));
                            inline_line(ui, tokens, &text, &mut actions);
                        });
                        ui.add_space(3.0);
                    }
                    ChangelogBlock::Divider => {
                        ui.add_space(4.0);
                        components::divider(ui, tokens);
                        ui.add_space(4.0);
                    }
                    ChangelogBlock::Code(text) => {
                        egui::Frame::new()
                            .fill(tokens.surface_alt.to_color32())
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(sanitize_text(&text).into_owned())
                                            .size(13.5)
                                            .monospace()
                                            .color(tokens.text.to_color32()),
                                    )
                                    .wrap(),
                                );
                            });
                        ui.add_space(6.0);
                    }
                }
            }
        },
    );
    actions
}

fn plain_inline(text: &str) -> String {
    let mut out = String::new();
    for segment in parse_inline(text) {
        match segment {
            InlineSegment::Text(s) | InlineSegment::Strong(s) | InlineSegment::Code(s) => {
                out.push_str(&s)
            }
            InlineSegment::Link { text, .. } => out.push_str(&text),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InlineSegment {
    Text(String),
    Strong(String),
    Code(String),
    Link { text: String, url: String },
}

fn parse_inline(input: &str) -> Vec<InlineSegment> {
    let mut segments = Vec::new();
    let mut rest = input;
    let mut plain = String::new();
    let flush = |plain: &mut String, segments: &mut Vec<InlineSegment>| {
        if !plain.is_empty() {
            segments.push(InlineSegment::Text(std::mem::take(plain)));
        }
    };
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
        {
            flush(&mut plain, &mut segments);
            segments.push(InlineSegment::Strong(after[..end].to_string()));
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            flush(&mut plain, &mut segments);
            segments.push(InlineSegment::Code(after[..end].to_string()));
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some(close) = after.find("](")
            && let Some(end) = after[close + 2..].find(')')
        {
            let text = after[..close].to_string();
            let url = after[close + 2..close + 2 + end].to_string();
            flush(&mut plain, &mut segments);
            segments.push(InlineSegment::Link { text, url });
            rest = &after[close + 2 + end + 1..];
            continue;
        }
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
            flush(&mut plain, &mut segments);
            let url = rest[..end].to_string();
            segments.push(InlineSegment::Link { text: url.clone(), url });
            rest = &rest[end..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    flush(&mut plain, &mut segments);
    segments
}

fn inline_line(ui: &mut Ui, tokens: &ThemeTokens, text: &str, actions: &mut Vec<ChangelogAction>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
        for segment in parse_inline(text) {
            match segment {
                InlineSegment::Text(text) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(display_text(&text).as_ref())
                                .size(14.5)
                                .color(tokens.text.to_color32()),
                        )
                        .wrap(),
                    );
                }
                InlineSegment::Strong(text) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(display_text(&text).as_ref())
                                .size(14.5)
                                .family(crate::widgets::fonts::face(
                                    ui.ctx(),
                                    crate::widgets::fonts::Weight::SemiBold,
                                ))
                                .color(tokens.text.to_color32()),
                        )
                        .wrap(),
                    );
                }
                InlineSegment::Code(text) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(display_text(&text).as_ref())
                                .size(13.5)
                                .monospace()
                                .color(tokens.text.to_color32())
                                .background_color(tokens.surface_alt.to_color32()),
                        )
                        .wrap(),
                    );
                }
                InlineSegment::Link { text, url } => {
                    if components::link_button(ui, tokens, &text, &url) {
                        actions.push(ChangelogAction::OpenUrl(url));
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_closes_the_changelog() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = ChangelogView { version: "v2.1.0".into(), notes: "Hi".into() };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            actions = show_changelog(ui, &tokens, &view);
        });
        out.textures_delta.clear();
        assert!(actions.contains(&ChangelogAction::Close));
    }

    fn collect_text(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<String>) {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in shapes {
            walk(&clipped.shape, out);
        }
    }

    #[test]
    fn changelog_layout_renders_heading_version_bullets_and_code() {
        let ctx = egui::Context::default();
        let tokens = crate::theme::ThemeTokens::dark();
        let view = ChangelogView {
            version: "v2.1.0".into(),
            notes: "## Fixes\n- first **bold** fix\n- second fix\n\n```\ncode block\n```".into(),
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(input, |ui| {
            actions = show_changelog(ui, &tokens, &view);
        });
        out.textures_delta.clear();
        assert!(actions.is_empty());
        let mut texts = Vec::new();
        collect_text(&out.shapes, &mut texts);
        let joined = texts.concat();
        assert!(joined.contains("What's new in Vyro"), "rendered: {joined:?}");
        assert!(joined.contains("v2.1.0"), "rendered: {joined:?}");
        assert!(joined.contains("Fixes"), "rendered: {joined:?}");
        assert!(joined.contains("first bold fix"), "rendered: {joined:?}");
        assert!(joined.contains("code block"), "rendered: {joined:?}");
    }

    #[test]
    fn inline_parser_finds_bold_code_links_and_bare_urls() {
        assert_eq!(
            parse_inline("Hi **there** `x` [site](https://a.test) https://b.test ok"),
            vec![
                InlineSegment::Text("Hi ".into()),
                InlineSegment::Strong("there".into()),
                InlineSegment::Text(" ".into()),
                InlineSegment::Code("x".into()),
                InlineSegment::Text(" ".into()),
                InlineSegment::Link { text: "site".into(), url: "https://a.test".into() },
                InlineSegment::Text(" ".into()),
                InlineSegment::Link { text: "https://b.test".into(), url: "https://b.test".into() },
                InlineSegment::Text(" ok".into()),
            ]
        );
    }
}
