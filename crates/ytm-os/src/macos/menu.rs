//! The macOS application and Edit menus (spec §3, §29; F007, F390).
//!
//! Builds `NSMenu` objects from [`crate::app_menu::model`] and installs them with
//! `NSApplication::setMainMenu:`. The standard selectors (`cut:`, `copy:`, `paste:`,
//! `selectAll:`, …) go to the responder chain, which is what lets Cmd+C/Cmd+V work in
//! the Settings text fields. Main-thread-only, like every AppKit call here; off the main
//! thread it reports `Unavailable` instead of crashing.

use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;
use ytm_core::CoreError;

use crate::app_menu::{self, AppMenuItem, MenuEntry};

/// The installed main menu, kept alive while installed.
struct InstalledMenu {
    _menu: Retained<NSMenu>,
}

// SAFETY: `NSMenu` is a main-thread-only AppKit object; access is serialised by this
// mutex and every path that touches it checks `MainThreadMarker`.
unsafe impl Send for InstalledMenu {}

static MENU: Mutex<Option<InstalledMenu>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<InstalledMenu>> {
    MENU.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn selector_for(action: &str) -> Option<Sel> {
    Some(match action {
        "orderFrontStandardAboutPanel:" => sel!(orderFrontStandardAboutPanel:),
        "hide:" => sel!(hide:),
        "hideOtherApplications:" => sel!(hideOtherApplications:),
        "unhideAllApplications:" => sel!(unhideAllApplications:),
        "terminate:" => sel!(terminate:),
        "undo:" => sel!(undo:),
        "redo:" => sel!(redo:),
        "cut:" => sel!(cut:),
        "copy:" => sel!(copy:),
        "paste:" => sel!(paste:),
        "selectAll:" => sel!(selectAll:),
        _ => return None,
    })
}

fn build_item(mtm: MainThreadMarker, entry: &MenuEntry) -> Retained<NSMenuItem> {
    let title = NSString::from_str(entry.label);
    let key = NSString::from_str(entry.key_equivalent);
    let selector = selector_for(entry.action);
    // SAFETY: `mtm` proves the main thread; a `None` selector for an unknown action
    // leaves a disabled-looking item rather than sending an arbitrary selector.
    unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &title, selector, &key) }
}

fn build_submenu(mtm: MainThreadMarker, model: &app_menu::AppMenu) -> Retained<NSMenu> {
    let submenu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(model.title));
    submenu.setAutoenablesItems(false);
    for item in &model.items {
        match item {
            AppMenuItem::Separator => {
                // SAFETY: creating a separator item on the main thread.
                let separator = NSMenuItem::separatorItem(mtm);
                submenu.addItem(&separator);
            }
            AppMenuItem::Action(entry) => {
                let item = build_item(mtm, entry);
                submenu.addItem(&item);
            }
        }
    }
    submenu
}

/// Installs the macOS main menu. Idempotent.
pub(crate) fn install() -> Result<(), CoreError> {
    let mut guard = lock();
    if guard.is_some() {
        return Ok(());
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return Err(CoreError::Unavailable("the macOS application menu (not on the main thread)"));
    };
    let main = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(""));
    main.setAutoenablesItems(false);
    for model in app_menu::model() {
        let submenu = build_submenu(mtm, &model);
        let title = NSString::from_str(model.title);
        // SAFETY: `mtm` proves the main thread; the top-level item has no action and the
        // submenu is retained by the main menu and by `InstalledMenu`.
        let top = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &title,
                None,
                &NSString::from_str(""),
            )
        };
        top.setSubmenu(Some(&submenu));
        main.addItem(&top);
    }
    let application = NSApplication::sharedApplication(mtm);
    // SAFETY: `setMainMenu:` is NSApplication's documented menu setter; the binder
    // generation pinned here does not emit it (same reason as the Dock menu).
    let _: () = unsafe { msg_send![&*application, setMainMenu: &*main] };
    *guard = Some(InstalledMenu { _menu: main });
    Ok(())
}

/// Removes the macOS main menu. Idempotent.
pub(crate) fn uninstall() {
    if let Some(installed) = lock().take() {
        if let Some(mtm) = MainThreadMarker::new() {
            let application = NSApplication::sharedApplication(mtm);
            // SAFETY: a nil `NSMenu*` clears the main menu.
            let _: () =
                unsafe { msg_send![&*application, setMainMenu: std::ptr::null::<NSMenu>()] };
        }
        let _ = installed;
    }
}

/// The installed top-level menu titles, for tests on a real Mac.
#[cfg(test)]
pub(crate) fn menu_titles() -> Vec<String> {
    let guard = lock();
    let Some(installed) = guard.as_ref() else {
        return Vec::new();
    };
    let items = installed._menu.itemArray();
    let mut titles = Vec::with_capacity(items.count());
    for index in 0..items.count() {
        titles.push(items.objectAtIndex(index).title().to_string());
    }
    titles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_off_the_main_thread_is_refused() {
        if MainThreadMarker::new().is_none() {
            let error = install().unwrap_err();
            assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
        }
    }

    #[test]
    fn every_model_action_has_a_selector() {
        for menu in app_menu::model() {
            for item in menu.items {
                if let AppMenuItem::Action(entry) = item {
                    assert!(
                        selector_for(entry.action).is_some(),
                        "no selector for {}",
                        entry.action
                    );
                }
            }
        }
    }

    #[test]
    fn uninstalling_when_idle_is_a_no_op() {
        uninstall();
        uninstall();
    }
}
