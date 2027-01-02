//! The macOS application and Edit menus as data (spec §3, §29; F007, F390).
//!
//! The original installed an app menu and an edit menu on macOS only and removed the
//! menu everywhere else. Keeping the model here means the
//! labels, selectors and key equivalents are testable on Linux, while
//! the macOS backend's `macos::menu` turns them into `NSMenu` objects on a real Mac.
//!
//! The Edit menu's standard selectors (`cut:`, `copy:`, `paste:`, `selectAll:`) are what
//! make Cmd+C/Cmd+V work in the Settings inputs.

/// The application menu title.
pub const APP_MENU_LABEL: &str = "Vyro";
/// The Edit menu title.
pub const EDIT_MENU_LABEL: &str = "Edit";

/// One selectable menu entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuEntry {
    /// Visible label.
    pub label: &'static str,
    /// AppKit action selector.
    pub action: &'static str,
    /// Key equivalent (empty when the item has no shortcut).
    pub key_equivalent: &'static str,
}

impl MenuEntry {
    /// Builds an entry.
    pub const fn new(
        label: &'static str,
        action: &'static str,
        key_equivalent: &'static str,
    ) -> Self {
        Self { label, action, key_equivalent }
    }
}

/// An entry in a top-level menu: an action or a separator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMenuItem {
    /// A selectable entry.
    Action(MenuEntry),
    /// A separator line.
    Separator,
}

/// One top-level menu and its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppMenu {
    /// Top-level menu title.
    pub title: &'static str,
    /// Entries in display order.
    pub items: Vec<AppMenuItem>,
}

/// The app menu: About, Hide/Hide Others/Show All, Quit.
pub fn app_menu() -> AppMenu {
    AppMenu {
        title: APP_MENU_LABEL,
        items: vec![
            AppMenuItem::Action(MenuEntry::new("About Vyro", "orderFrontStandardAboutPanel:", "")),
            AppMenuItem::Separator,
            AppMenuItem::Action(MenuEntry::new("Hide Vyro", "hide:", "h")),
            AppMenuItem::Action(MenuEntry::new("Hide Others", "hideOtherApplications:", "")),
            AppMenuItem::Action(MenuEntry::new("Show All", "unhideAllApplications:", "")),
            AppMenuItem::Separator,
            AppMenuItem::Action(MenuEntry::new("Quit Vyro", "terminate:", "q")),
        ],
    }
}

/// The Edit menu with the standard clipboard selectors.
pub fn edit_menu() -> AppMenu {
    AppMenu {
        title: EDIT_MENU_LABEL,
        items: vec![
            AppMenuItem::Action(MenuEntry::new("Undo", "undo:", "z")),
            AppMenuItem::Action(MenuEntry::new("Redo", "redo:", "Z")),
            AppMenuItem::Separator,
            AppMenuItem::Action(MenuEntry::new("Cut", "cut:", "x")),
            AppMenuItem::Action(MenuEntry::new("Copy", "copy:", "c")),
            AppMenuItem::Action(MenuEntry::new("Paste", "paste:", "v")),
            AppMenuItem::Action(MenuEntry::new("Select All", "selectAll:", "a")),
        ],
    }
}

/// Both top-level menus, in the original's order.
pub fn model() -> Vec<AppMenu> {
    vec![app_menu(), edit_menu()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f007_and_f390_the_app_and_edit_menus_match_the_original_roles() {
        let menus = model();
        assert_eq!(menus.len(), 2);
        assert_eq!(menus[0].title, "Vyro");
        assert_eq!(menus[1].title, "Edit");

        let app_labels: Vec<&str> = menus[0]
            .items
            .iter()
            .filter_map(|item| match item {
                AppMenuItem::Action(entry) => Some(entry.label),
                AppMenuItem::Separator => None,
            })
            .collect();
        assert!(app_labels.contains(&"About Vyro"));
        assert!(app_labels.contains(&"Hide Vyro"));
        assert!(app_labels.contains(&"Quit Vyro"));
        assert!(menus[0].items.contains(&AppMenuItem::Action(MenuEntry::new(
            "Quit Vyro",
            "terminate:",
            "q"
        ))));

        let edit_labels: Vec<&str> = menus[1]
            .items
            .iter()
            .filter_map(|item| match item {
                AppMenuItem::Action(entry) => Some(entry.label),
                AppMenuItem::Separator => None,
            })
            .collect();
        assert_eq!(edit_labels, vec!["Undo", "Redo", "Cut", "Copy", "Paste", "Select All"]);
        for (label, selector, key) in [
            ("Cut", "cut:", "x"),
            ("Copy", "copy:", "c"),
            ("Paste", "paste:", "v"),
            ("Select All", "selectAll:", "a"),
        ] {
            assert!(
                menus[1].items.contains(&AppMenuItem::Action(MenuEntry::new(label, selector, key))),
                "missing Edit entry {label}"
            );
        }
    }
}
