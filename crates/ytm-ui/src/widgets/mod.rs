//! Reusable native widgets for the egui shell.
//!
//! Owned by the pages/widgets engineer: track rows, cards, shelves, the full
//! player bar, context menus, the add-to-playlist dialog, virtualized lists,
//! artwork painting, icons, contrast-safe style helpers and lazy system fonts.
//! Widgets read plain data and return `UiAction`s (or small local-open intents);
//! they never call `MusicApi`, a player backend or a store.

pub mod add_to_playlist;
pub mod artwork;
pub mod bidi;
pub mod card;
pub mod context_menu;
pub mod controls;
pub mod cover_art;
pub mod fonts;
pub mod home_cards;
pub mod icons;
pub mod intent;
pub mod judge;
pub mod loading_screen;
pub mod mood_slider;
pub mod motion;
pub mod notice;
pub mod now_card;
pub mod paint;
pub mod play_disc;
pub mod player_bar;
pub mod playing;
pub mod shelf;
pub mod skeleton;
pub mod style;
pub mod tile;
pub mod track_row;
pub mod virtual_list;
pub mod volume;
pub mod write_block;

/// Formats a number of seconds as `m:ss` or `h:mm:ss`.
pub fn format_time(seconds: u32) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// Formats an optional track duration (`--:--` when unknown/live).
pub fn format_duration(seconds: Option<u32>) -> String {
    match seconds {
        Some(seconds) if seconds > 0 => format_time(seconds),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_formatting_handles_minutes_and_hours() {
        assert_eq!(format_time(0), "0:00");
        assert_eq!(format_time(65), "1:05");
        assert_eq!(format_time(3661), "1:01:01");
        assert_eq!(format_duration(Some(200)), "3:20");
        assert_eq!(format_duration(None), "");
        assert_eq!(format_duration(Some(0)), "");
    }
}
