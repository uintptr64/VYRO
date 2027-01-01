//! Settings > Playback > Audio quality, kept apart from the rest of the page.

use egui::{RichText, Sense, Ui, Vec2};
use ytm_core::speed::{
    PLAYBACK_SPEED_CHOICES, clamp_playback_speed, playback_speed_key, playback_speed_label,
};

use super::components::{self, ButtonKind, Icon};
use super::settings::{RowOptions, SettingsAction, setting_row};
use crate::theme::ThemeTokens;

/// What the Audio quality section shows.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioQualityView {
    /// `playback.audioQuality`: `best`, `high`, `normal` or `data-saver`.
    pub level: String,
    /// `playback.audioFormat`: `auto`, `opus` or `aac`.
    pub format: String,
    /// `playback.premiumQuality`.
    pub premium: bool,
    /// Whether a route that can be offered Premium formats exists.
    pub premium_streams_available: bool,
    /// `playback.preferAlbumVersions`.
    pub prefer_album_versions: bool,
    /// `playback.transition`: `off`, `gapless`, `smart` or `crossfade`.
    pub transition: String,
    /// `playback.crossfadeSeconds`.
    pub crossfade_seconds: i64,
    /// `playback.speed`, 0.5x–2.0x (1.0 is normal).
    pub speed: f32,
    /// `playback.loudnessNormalization` (boost-only, on by default).
    pub loudness_normalization: bool,
    /// `playback.loudnessTargetLufs`, -14..=-8 LUFS.
    pub loudness_target_lufs: f64,
    /// The current track's own integrated loudness (before our gain).
    pub loudness_measured_lufs: Option<f32>,
    /// The boost currently applied to the current track, in dB.
    pub loudness_gain_db: Option<f32>,
    /// The current track is a live stream (rolling measurement).
    pub loudness_live: bool,
    /// The whole track has been measured.
    pub loudness_complete: bool,
    /// A seek jumped past a part, which the measurement misses.
    pub loudness_partial: bool,
    /// The track's peaks allow less boost than the target asks for.
    pub loudness_capped: bool,
    /// Plays unchanged now; the measurement applies the next time.
    pub loudness_next_play: bool,
    /// The format really playing, e.g. `Opus · 141 kbps · 48 kHz`.
    pub now_playing: Option<String>,
    /// Why the wish could not be met for this song.
    pub note: Option<String>,
    /// The song playing was chosen under other settings.
    pub can_apply_now: bool,
    /// One line on what the Premium route is doing; empty hides it.
    pub premium_status: String,
    /// The switch is only usable with a signed-in account.
    pub premium_signed_in: bool,
    /// `playback.premiumWarningAccepted`: the warning was accepted once.
    pub premium_warning_accepted: bool,
}

impl Default for AudioQualityView {
    fn default() -> Self {
        Self {
            level: "best".to_owned(),
            format: "auto".to_owned(),
            premium: false,
            premium_streams_available: false,
            prefer_album_versions: true,
            transition: "smart".to_owned(),
            crossfade_seconds: 6,
            speed: ytm_core::speed::DEFAULT_PLAYBACK_SPEED,
            loudness_normalization: true,
            loudness_target_lufs: -14.0,
            loudness_measured_lufs: None,
            loudness_gain_db: None,
            loudness_live: false,
            loudness_complete: false,
            loudness_partial: false,
            loudness_capped: false,
            loudness_next_play: false,
            now_playing: None,
            note: None,
            can_apply_now: false,
            premium_status: String::new(),
            premium_signed_in: false,
            premium_warning_accepted: false,
        }
    }
}

const LEVELS: [(&str, &str, &str); 4] = [
    ("best", "Best available", "The highest offered, usually about 130–160 kbps."),
    ("high", "High", "About 130–160 kbps, never more."),
    ("normal", "Normal", "About 70 kbps (about 128 kbps in AAC)."),
    ("data-saver", "Data saver", "About 50 kbps."),
];
const TRANSITIONS: [(&str, &str, &str); 4] = [
    ("off", "Off", "Each song starts on its own."),
    ("gapless", "Gapless", "The next song follows without a break."),
    ("smart", "Smart", "Gapless inside an album; otherwise a fade that fits how the song ends."),
    ("crossfade", "Crossfade", "A fade of fixed length; gapless inside an album."),
];
const FORMATS: [(&str, &str); 3] = [("auto", "Automatic"), ("opus", "Opus"), ("aac", "AAC")];

/// The warning under the Premium switch.
pub const PREMIUM_NOTE: &str = "Plays about 256 kbps when your account offers it. This uses your real YouTube account through an unofficial client, and YouTube may block accounts that do this.";

pub(crate) fn pills<'a>(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    key: &'static str,
    current: &str,
    choices: impl Iterator<Item = (&'a str, &'a str)>,
    actions: &mut Vec<SettingsAction>,
) {
    ui.horizontal_wrapped(|ui| {
        for (value, label) in choices {
            let selected = current == value;
            let response = components::pill(ui, tokens, label, selected, true);
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("settings.{key}.{value}"),
                response.rect,
                response.has_focus()
            );
            if response.clicked() && !selected {
                actions.push(SettingsAction::SetString { key, value: value.to_owned() });
            }
        }
    });
}

fn hint(ui: &mut Ui, tokens: &ThemeTokens, text: &str) {
    let color = components::muted_on(tokens, tokens.background.to_color32());
    ui.add(egui::Label::new(RichText::new(text).size(13.0).color(color)).wrap());
}

/// Draws the section: one card.
pub(crate) fn audio_quality_section(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AudioQualityView,
    actions: &mut Vec<SettingsAction>,
) {
    components::group(ui, tokens, Some("Audio quality"), |ui| {
        audio_quality_rows(ui, tokens, view, actions);
    });
    components::group(ui, tokens, Some("Loudness normalization"), |ui| {
        loudness_rows(ui, tokens, view, actions);
    });
    components::group(ui, tokens, Some("Playback speed"), |ui| {
        speed_rows(ui, tokens, view, actions);
    });
    components::group(ui, tokens, Some("Song transitions"), |ui| {
        transition_rows(ui, tokens, view, actions);
    });
}

/// The line shown under the loudness controls, in this order: the song's own
/// measured loudness, the gain applied to it, and what results. A number from
/// only part of the song says so.
pub(crate) fn loudness_status_text(view: &AudioQualityView) -> String {
    let target = view.loudness_target_lufs.clamp(-14.0, -8.0);
    if !view.loudness_normalization {
        return format!("Loudness: off · {target:.0} LUFS target");
    }
    let Some(gain) = view.loudness_gain_db else {
        return format!("Loudness: {target:.0} LUFS target · no track playing");
    };
    let applied =
        if gain > 0.005 { format!("gain +{gain:.1} dB") } else { "gain 0.0 dB".to_owned() };
    let mut text = match view.loudness_measured_lufs {
        Some(lufs) if view.loudness_complete => format!(
            "Song measured at {lufs:.1} LUFS · {applied} · plays at {:.1} LUFS",
            lufs + gain
        ),
        Some(lufs) => {
            let how = if view.loudness_live {
                "Live stream"
            } else if view.loudness_partial {
                "Part of the song skipped"
            } else {
                "Measuring the song…"
            };
            format!("{how} (so far {lufs:.1} LUFS, not final) · {applied}")
        }
        None if view.loudness_complete => format!("Silent song · {applied}"),
        None => format!("Measuring the song… · {applied}"),
    };
    text.push_str(&format!(" · target {target:.0} LUFS"));
    if view.loudness_capped {
        text.push_str(" · boost held back by the song's peaks");
    } else if view.loudness_complete
        && gain <= 0.005
        && view.loudness_measured_lufs.is_some_and(|lufs| f64::from(lufs) >= target)
    {
        text.push_str(" · at or above the target, so left unchanged");
    }
    if view.loudness_next_play {
        text.push_str(" · any boost starts the next time it plays");
    }
    text
}

fn loudness_rows(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AudioQualityView,
    actions: &mut Vec<SettingsAction>,
) {
    let mut enabled = view.loudness_normalization;
    let options = RowOptions::new("Loudness normalization").description(
        "Boosts quieter songs towards the target, as far as their peaks allow. Louder songs are left unchanged; nothing is compressed or limited.",
    );
    setting_row(ui, tokens, options, 52.0, |ui| {
        if components::toggle_probed(
            ui,
            tokens,
            &mut enabled,
            true,
            "Normalize loudness",
            "settings.playback.loudness.toggle",
        ) {
            actions.push(SettingsAction::SetBool {
                key: "playback.loudnessNormalization",
                value: enabled,
            });
        }
    });
    let mut target = view.loudness_target_lufs.clamp(-14.0, -8.0);
    let options = RowOptions::new("Target loudness")
        .description("Quieter songs are raised up to this integrated loudness (LUFS).");
    setting_row(ui, tokens, options, 252.0, |ui| {
        ui.label(format!("{target:.0} LUFS"));
        let (changed, response) = components::float_slider_response(
            ui,
            tokens,
            &mut target,
            -14.0,
            -8.0,
            1.0,
            "Target loudness",
            150.0,
            view.loudness_normalization,
        );
        crate::probe_record!(
            ui.ctx(),
            "main",
            "settings.playback.loudness.target",
            response.rect,
            response.has_focus()
        );
        if changed {
            actions.push(SettingsAction::SetNumber {
                key: "playback.loudnessTargetLufs",
                value: target.round(),
            });
        }
    });
    let status = loudness_status_text(view);
    let color = components::muted_on(tokens, tokens.background.to_color32());
    let response = ui.add(egui::Label::new(RichText::new(status).size(13.0).color(color)).wrap());
    crate::probe_record!(
        ui.ctx(),
        "main",
        "settings.playback.loudness.status",
        response.rect,
        false
    );
}

fn speed_rows(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AudioQualityView,
    actions: &mut Vec<SettingsAction>,
) {
    let current = clamp_playback_speed(view.speed);
    ui.horizontal_wrapped(|ui| {
        for speed in PLAYBACK_SPEED_CHOICES {
            let label = playback_speed_label(speed);
            let selected = (current - speed).abs() < 0.005;
            let response = components::pill(ui, tokens, &label, selected, true);
            crate::probe_record!(
                ui.ctx(),
                "main",
                &format!("settings.playback.speed.{}", playback_speed_key(speed)),
                response.rect,
                response.has_focus()
            );
            if response.clicked() && !selected {
                actions.push(SettingsAction::SetNumber {
                    key: "playback.speed",
                    value: f64::from(speed),
                });
            }
        }
    });
    hint(
        ui,
        tokens,
        "Keeps voices and instruments at their natural pitch. Useful for podcasts and audiobooks.",
    );
}

fn transition_rows(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AudioQualityView,
    actions: &mut Vec<SettingsAction>,
) {
    // Unknown stored values behave as `smart`.
    let mode =
        TRANSITIONS.iter().find(|(id, ..)| *id == view.transition).unwrap_or(&TRANSITIONS[2]);
    pills(
        ui,
        tokens,
        "playback.transition",
        mode.0,
        TRANSITIONS.iter().map(|(id, label, _)| (*id, *label)),
        actions,
    );
    hint(ui, tokens, mode.2);
    let (label, description) = match mode.0 {
        "smart" => ("Longest fade", "The most two songs may overlap, in seconds."),
        "crossfade" => ("Fade length", "How long two songs overlap, in seconds."),
        _ => return,
    };
    let mut seconds = view.crossfade_seconds.clamp(1, 12);
    let options = RowOptions::new(label).description(description);
    setting_row(ui, tokens, options, 214.0, |ui| {
        if components::int_slider(ui, tokens, &mut seconds, 1, 12, 1, label, 150.0, true) {
            actions.push(SettingsAction::SetInteger {
                key: "playback.crossfadeSeconds",
                value: seconds,
            });
        }
    });
}

fn audio_quality_rows(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AudioQualityView,
    actions: &mut Vec<SettingsAction>,
) {
    // Unknown stored values behave as the default, so show them as that.
    let level = LEVELS.iter().find(|(id, ..)| *id == view.level).unwrap_or(&LEVELS[0]);
    let format = FORMATS.iter().find(|(id, _)| *id == view.format).unwrap_or(&FORMATS[0]);
    hint(ui, tokens, "Quality");
    pills(
        ui,
        tokens,
        "playback.audioQuality",
        level.0,
        LEVELS.iter().map(|(id, label, _)| (*id, *label)),
        actions,
    );
    let premium_on = view.premium && view.premium_streams_available;
    if premium_on && level.0 == "best" {
        hint(ui, tokens, "Up to about 256 kbps with Premium.");
    } else {
        hint(ui, tokens, level.2);
    }
    ui.add_space(6.0);
    hint(ui, tokens, "Format");
    pills(ui, tokens, "playback.audioFormat", format.0, FORMATS.into_iter(), actions);
    hint(ui, tokens, "Automatic picks whichever sounds better; Opus usually does.");
    ui.add_space(8.0);

    premium_rows(ui, tokens, view, actions);
    let mut prefer_album = view.prefer_album_versions;
    let options = RowOptions::new("Prefer album versions").description(
        "Plays the album song instead of its music video when YouTube Music has both.",
    );
    setting_row(ui, tokens, options, 52.0, |ui| {
        if components::toggle(ui, tokens, &mut prefer_album, true, "Prefer album versions") {
            actions.push(SettingsAction::SetBool {
                key: "playback.preferAlbumVersions",
                value: prefer_album,
            });
        }
    });
    match &view.now_playing {
        Some(playing) => hint(ui, tokens, &format!("Now playing: {playing}")),
        None => hint(ui, tokens, "Nothing is playing. Changes apply from the next song."),
    };
    if let Some(note) = &view.note {
        hint(ui, tokens, note);
    }
    if view.can_apply_now {
        ui.add_space(2.0);
        hint(ui, tokens, "Your changes apply from the next song.");
        ui.add_space(2.0);
        if components::button(ui, tokens, "Apply now", ButtonKind::Secondary, true).clicked() {
            actions.push(SettingsAction::ApplyAudioQualityNow);
        }
    }
    ui.add_space(6.0);
}

const ASKING: &str = "premium-asking";
/// Shown once, before Premium is first switched on. The switch's own text says
/// what the risk is.
const TURN_ON_WARNING: &str = "Turn Premium quality on? Your account is used for the next songs.";

/// Opens the warning, as a first press of the switch does.
pub fn ask_premium_warning(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(ASKING), true));
}

/// The status line; one that says Premium stopped working carries the warning
/// sign and colour.
fn status_line(ui: &mut Ui, tokens: &ThemeTokens, text: &str) {
    let stopped = text.starts_with("Stopped by YouTube") || text.contains("until you restart");
    if !stopped {
        return hint(ui, tokens, text);
    }
    let color = components::warning_on(tokens, tokens.background.to_color32());
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
        components::draw_icon(ui.painter(), rect, Icon::Warning, color);
        ui.add(egui::Label::new(RichText::new(text).size(13.0).color(color)).wrap());
    });
}

/// The Premium switch, its one-time warning and the status line.
fn premium_rows(
    ui: &mut Ui,
    tokens: &ThemeTokens,
    view: &AudioQualityView,
    actions: &mut Vec<SettingsAction>,
) {
    let available = view.premium_streams_available;
    let usable = available && view.premium_signed_in;
    let mut premium = view.premium && available;
    let unavailable = if available {
        format!("Sign in to use it. {PREMIUM_NOTE}")
    } else {
        format!("Not available yet. {PREMIUM_NOTE}")
    };
    let options = RowOptions::new("Premium quality (up to about 256 kbps)");
    let options =
        if usable { options.description(PREMIUM_NOTE) } else { options.disabled(&unavailable) };
    let set = |key| SettingsAction::SetBool { key, value: true };
    let asking = egui::Id::unique(ASKING);
    setting_row(ui, tokens, options, 52.0, |ui| {
        if components::toggle(ui, tokens, &mut premium, usable, "Premium quality") {
            if premium && !view.premium_warning_accepted {
                ui.data_mut(|data| data.insert_temp(asking, true));
            } else {
                actions.push(SettingsAction::SetBool {
                    key: "playback.premiumQuality",
                    value: premium,
                });
            }
        }
    });
    let asked = ui.data(|data| data.get_temp::<bool>(asking)).unwrap_or(false);
    let asking_now = asked && usable && !view.premium;
    if asking_now {
        ui.add(egui::Label::new(TURN_ON_WARNING).wrap());
        ui.horizontal(|ui| {
            if components::button(ui, tokens, "Cancel", ButtonKind::Secondary, true).clicked() {
                ui.data_mut(|data| data.insert_temp(asking, false));
            }
            if components::button(ui, tokens, "Turn on", ButtonKind::Primary, true).clicked() {
                ui.data_mut(|data| data.insert_temp(asking, false));
                actions.push(set("playback.premiumWarningAccepted"));
                actions.push(set("playback.premiumQuality"));
            }
        });
    }
    // The open question stands alone.
    if !asking_now && !view.premium_status.is_empty() {
        status_line(ui, tokens, &view.premium_status);
    }
    ui.add_space(8.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(view: &AudioQualityView) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let tokens = ThemeTokens::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            audio_quality_section(ui, &tokens, view, &mut Vec::new());
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        output.shapes.iter().for_each(|clipped| walk(&clipped.shape, &mut texts));
        texts
    }

    #[test]
    fn playback_speed_pills_show_and_emit_the_selected_speed() {
        let ctx = egui::Context::default();
        let mut view = AudioQualityView::default();
        assert!(shows(&ctx, &view, "1x"));
        for label in ["0.5x", "0.75x", "1.25x", "1.5x", "1.75x", "2x"] {
            assert!(shows(&ctx, &view, label), "missing speed choice {label}");
        }
        let actions = click(&ctx, &view, "1.5x");
        assert_eq!(actions, vec![SettingsAction::SetNumber { key: "playback.speed", value: 1.5 }]);
        view.speed = 2.0;
        assert!(shows(&ctx, &view, "2x"));
        let actions = click(&ctx, &view, "2x");
        assert!(actions.is_empty(), "selected speed emitted {actions:?}");
    }

    #[test]
    fn premium_is_marked_not_available_until_the_route_exists() {
        let mut view = AudioQualityView::default();
        assert!(draw(&view).iter().any(|text| text.starts_with("Not available yet.")));
        view.premium_streams_available = true;
        assert!(!draw(&view).iter().any(|text| text.starts_with("Not available yet.")));
    }

    #[test]
    fn the_best_quality_hint_follows_the_premium_switch() {
        let with = "Up to about 256 kbps with Premium.";
        assert!(draw(&signed_in()).iter().any(|text| text == with));
        let off = AudioQualityView { premium: false, ..signed_in() };
        assert!(!draw(&off).iter().any(|text| text == with));
    }

    #[test]
    fn the_length_slider_shows_only_where_it_applies() {
        let mut view = AudioQualityView::default();
        for (mode, label) in [("smart", Some("Longest fade")), ("crossfade", Some("Fade length"))]
            .into_iter()
            .chain([("gapless", None), ("off", None)])
        {
            view.transition = mode.to_owned();
            let texts = draw(&view);
            assert!(texts.iter().any(|text| text == "Song transitions"), "{texts:?}");
            for wanted in ["Longest fade", "Fade length"] {
                assert_eq!(
                    texts.iter().any(|text| text == wanted),
                    label == Some(wanted),
                    "{mode}"
                );
            }
        }
    }

    #[test]
    fn what_is_playing_and_why_are_shown() {
        let view = AudioQualityView {
            now_playing: Some("Opus · 141 kbps · 48 kHz".to_owned()),
            note: Some("AAC isn't offered for this song, so it plays in Opus.".to_owned()),
            can_apply_now: true,
            ..AudioQualityView::default()
        };
        let texts = draw(&view);
        for want in ["Now playing: Opus · 141 kbps · 48 kHz", "Apply now"] {
            assert!(texts.iter().any(|text| text == want), "{want}: {texts:?}");
        }
    }

    /// One frame with `events`; returns the drawn texts with their centres.
    fn frame(
        ctx: &egui::Context,
        view: &AudioQualityView,
        events: Vec<egui::Event>,
        actions: &mut Vec<SettingsAction>,
    ) -> Vec<(String, egui::Pos2)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let centre = text.pos + text.galley.size() * 0.5;
                    out.push((text.galley.text().to_owned(), centre));
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
                _ => {}
            }
        }
        let tokens = ThemeTokens::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 1600.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            audio_quality_section(ui, &tokens, view, actions);
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        output.shapes.iter().for_each(|clipped| walk(&clipped.shape, &mut texts));
        texts
    }

    /// Clicks the control labelled `label` and returns what it asked for.
    fn click(ctx: &egui::Context, view: &AudioQualityView, label: &str) -> Vec<SettingsAction> {
        let mut actions = Vec::new();
        let texts = frame(ctx, view, Vec::new(), &mut actions);
        let at = texts.iter().find(|(text, _)| text == label).map(|(_, at)| *at);
        let at = at.unwrap_or_else(|| panic!("no {label}: {texts:?}"));
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(ctx, view, vec![egui::Event::PointerMoved(at), button(true)], &mut actions);
        frame(ctx, view, vec![button(false)], &mut actions);
        actions
    }

    #[test]
    fn loudness_toggle_target_and_status_are_shown() {
        let ctx = egui::Context::default();
        let mut view = AudioQualityView::default();
        assert!(shows(&ctx, &view, "Loudness normalization"));
        assert!(shows(&ctx, &view, "Target loudness"));
        let actions = click(&ctx, &view, "Loudness normalization");
        // The label click is on the row label, not the switch; use the switch
        // through its accessible name instead.
        assert!(actions.is_empty());
        let switch_actions = press_loudness_switch(&ctx, &view);
        assert_eq!(
            switch_actions,
            [SettingsAction::SetBool { key: "playback.loudnessNormalization", value: false }]
        );
        view.loudness_normalization = false;
        let status = loudness_status_text(&view);
        assert!(status.contains("Loudness: off") && status.contains("-14 LUFS target"), "{status}");
        view.loudness_normalization = true;
        view.loudness_measured_lufs = Some(-20.5);
        view.loudness_gain_db = Some(6.5);
        view.loudness_complete = true;
        let status = loudness_status_text(&view);
        assert!(status.contains("target -14 LUFS"), "{status}");
        assert!(status.contains("-20.5 LUFS"), "{status}");
        assert!(status.contains("+6.5 dB"), "{status}");
        // Louder than target: unchanged, not attenuated.
        view.loudness_measured_lufs = Some(-9.2);
        view.loudness_gain_db = Some(0.0);
        let status = loudness_status_text(&view);
        assert!(status.starts_with("Song measured at -9.2 LUFS · gain 0.0 dB"), "{status}");
        assert!(status.contains("left unchanged"), "{status}");
        view.loudness_capped = true;
        assert!(loudness_status_text(&view).contains("held back by the song's peaks"));
        view.loudness_complete = false;
        assert!(loudness_status_text(&view).contains("not final"));
        view.loudness_live = true;
        assert!(loudness_status_text(&view).starts_with("Live stream"));
    }

    fn press_loudness_switch(ctx: &egui::Context, view: &AudioQualityView) -> Vec<SettingsAction> {
        ctx.enable_accesskit();
        let tokens = ThemeTokens::default();
        let mut actions = Vec::new();
        let mut run = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 1800.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                audio_quality_section(ui, &tokens, view, &mut actions);
            });
            output.textures_delta.clear();
            output.platform_output.accesskit_update
        };
        let update = run(Vec::new()).expect("accesskit");
        let bounds = update
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Normalize loudness"))
            .and_then(|(_, node)| node.bounds())
            .expect("the Loudness normalization switch");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        run(vec![egui::Event::PointerMoved(at), button(true)]);
        run(vec![button(false)]);
        actions
    }

    fn signed_in() -> AudioQualityView {
        AudioQualityView {
            premium: true,
            premium_streams_available: true,
            premium_signed_in: true,
            ..AudioQualityView::default()
        }
    }

    fn shows(ctx: &egui::Context, view: &AudioQualityView, label: &str) -> bool {
        frame(ctx, view, Vec::new(), &mut Vec::new()).iter().any(|(text, _)| text == label)
    }

    /// Presses the Premium switch, found by its accessible name (it draws no
    /// text of its own), and returns what it asked for.
    fn press_switch(ctx: &egui::Context, view: &AudioQualityView) -> Vec<SettingsAction> {
        ctx.enable_accesskit();
        let tokens = ThemeTokens::default();
        let mut actions = Vec::new();
        let mut run = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 1600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                audio_quality_section(ui, &tokens, view, &mut actions);
            });
            output.textures_delta.clear();
            output.platform_output.accesskit_update
        };
        let update = run(Vec::new()).expect("accesskit");
        let bounds = update
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Premium quality"))
            .and_then(|(_, node)| node.bounds())
            .expect("the Premium switch");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        run(vec![egui::Event::PointerMoved(at), button(true)]);
        run(vec![button(false)]);
        actions
    }

    #[test]
    fn the_first_switch_on_warns_and_cancel_changes_nothing() {
        let ctx = egui::Context::default();
        let view = AudioQualityView { premium: false, ..signed_in() };
        assert_eq!(press_switch(&ctx, &view), []);
        assert!(shows(&ctx, &view, TURN_ON_WARNING));
        assert_eq!(click(&ctx, &view, "Cancel"), []);
        assert!(!shows(&ctx, &view, "Turn on"));
    }

    #[test]
    fn the_status_line_is_hidden_while_the_question_is_open() {
        let ctx = egui::Context::default();
        let view =
            AudioQualityView { premium: false, premium_status: "Off.".to_owned(), ..signed_in() };
        assert!(shows(&ctx, &view, "Off."));
        ask_premium_warning(&ctx);
        assert!(shows(&ctx, &view, TURN_ON_WARNING) && !shows(&ctx, &view, "Off."));
    }

    #[test]
    fn turn_on_stores_the_acceptance_and_the_switch() {
        let ctx = egui::Context::default();
        let view = AudioQualityView { premium: false, ..signed_in() };
        ask_premium_warning(&ctx);
        let set = |key| SettingsAction::SetBool { key, value: true };
        assert_eq!(
            click(&ctx, &view, "Turn on"),
            [set("playback.premiumWarningAccepted"), set("playback.premiumQuality")]
        );
    }

    #[test]
    fn once_accepted_the_switch_does_not_warn() {
        let ctx = egui::Context::default();
        let view =
            AudioQualityView { premium: false, premium_warning_accepted: true, ..signed_in() };
        assert_eq!(
            press_switch(&ctx, &view),
            [SettingsAction::SetBool { key: "playback.premiumQuality", value: true }]
        );
        assert!(!shows(&ctx, &view, "Turn on"));
    }

    #[test]
    fn signed_out_the_switch_does_nothing() {
        let ctx = egui::Context::default();
        let view =
            AudioQualityView { premium_streams_available: true, ..AudioQualityView::default() };
        assert_eq!(press_switch(&ctx, &view), []);
        assert!(!shows(&ctx, &view, TURN_ON_WARNING));
    }
}
