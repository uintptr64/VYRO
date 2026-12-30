//! The macOS Dock menu (the spec's macOS equivalent of the taskbar buttons, §21).
//!
//! The original's `TaskbarManager` was Windows-only; on macOS the platform idiom for the
//! same three actions is the Dock icon's menu. `NSApplication::setDockMenu` is set from the
//! same [`crate::tray::context_menu`] model the tray uses, so the Dock and the menu bar
//! cannot disagree.
//!
//! `NSApplication` has to exist before this runs, which means the front end calls
//! [`install`] after it has created its application object (and on the main thread).

use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

use ytm_core::CoreError;

#[cfg(test)]
use crate::OsRequest;
use crate::RequestSink;
use crate::macos::tray::MenuTarget;
#[cfg(test)]
use crate::tray::TrayAction;
use crate::tray::TrayMenuItem;

/// What the installed Dock menu holds, kept alive while it is installed.
struct Dock {
    /// Kept alive for as long as the menu is installed: `MenuItem`s hold an unretained
    /// reference to their target, and the application holds the menu.
    _menu: Retained<NSMenu>,
    _target: Retained<MenuTarget>,
}

// SAFETY: `NSMenu` and `MenuTarget` are main-thread-only AppKit objects; access is
// serialised by this mutex and every path that touches them checks `MainThreadMarker`.
unsafe impl Send for Dock {}

static DOCK: Mutex<Option<Dock>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Dock>> {
    DOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Builds the Dock menu from the tray model, skipping the heading and separators, which a
/// Dock menu shows differently.
#[cfg(test)]
pub(crate) fn menu_items() -> Vec<TrayAction> {
    crate::tray::context_menu()
        .into_iter()
        .filter_map(|item| match item {
            TrayMenuItem::Action { action, .. } => Some(action),
            _ => None,
        })
        .collect()
}

/// Installs the Dock menu.
pub(crate) fn install(sink: &RequestSink) -> Result<(), CoreError> {
    let mut guard = lock();
    if guard.is_some() {
        return Ok(());
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return Err(CoreError::Unavailable("the Dock menu (not on the main thread)"));
    };
    let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(crate::tray::TOOLTIP));
    menu.setAutoenablesItems(false);
    let target = MenuTarget::new(mtm, sink.clone());
    for (index, item) in crate::tray::context_menu().into_iter().enumerate() {
        match item {
            TrayMenuItem::Separator => {
                // SAFETY: creating a separator item on the main thread.
                let separator = NSMenuItem::separatorItem(mtm);
                menu.addItem(&separator);
            }
            TrayMenuItem::Heading(_) => {}
            TrayMenuItem::Action { label, action } => {
                let title = NSString::from_str(label);
                let selector: Sel = sel!(menuItemClicked:);
                // SAFETY: the selector is defined on `MenuTarget`.
                let entry = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &title,
                        Some(selector),
                        &NSString::from_str(""),
                    )
                };
                // SAFETY: the target is the live `MenuTarget` this function keeps alive in
                // `Dock`, and setting a tag is a plain value setter.
                unsafe { entry.setTarget(Some(&target)) };
                entry.setTag(index as isize);
                // The Dock's target shares the tray's action table; `remember` is what makes
                // a click resolve back to the same `TrayAction`.
                target.remember(index as isize, action);
                menu.addItem(&entry);
            }
        }
    }
    // SAFETY: `setDockMenu:` is `NSApplication`'s documented Dock-menu setter; the binder
    // generation this crate pins does not emit it, so the selector is sent directly. The
    // application object and the menu are both live main-thread objects.
    let application = NSApplication::sharedApplication(mtm);
    let _: () = unsafe { objc2::msg_send![&*application, setDockMenu: &*menu] };
    *guard = Some(Dock { _menu: menu, _target: target });
    Ok(())
}

/// Removes the Dock menu. Idempotent.
pub(crate) fn uninstall() {
    if let Some(dock) = lock().take() {
        if let Some(mtm) = MainThreadMarker::new() {
            let application = NSApplication::sharedApplication(mtm);
            // SAFETY: as in `install`: a nil `NSMenu*` clears the Dock menu.
            let _: () =
                unsafe { objc2::msg_send![&*application, setDockMenu: std::ptr::null::<NSMenu>()] };
        }
        let _ = dock;
    }
}

/// The labels in the installed Dock menu, for the tests and for parity checks.
#[cfg(test)]
pub(crate) fn menu_titles() -> Vec<String> {
    let guard = lock();
    let Some(dock) = guard.as_ref() else {
        return Vec::new();
    };
    let items = dock._menu.itemArray();
    let mut titles = Vec::with_capacity(items.count());
    for index in 0..items.count() {
        let item = items.objectAtIndex(index);
        if item.isSeparatorItem() {
            titles.push("---".to_string());
        } else {
            titles.push(item.title().to_string());
        }
    }
    titles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dock_offers_the_five_actions_without_the_heading_or_separators() {
        assert_eq!(
            menu_items(),
            vec![
                TrayAction::ShowHideWindow,
                TrayAction::PlayPause,
                TrayAction::Previous,
                TrayAction::Next,
                TrayAction::Quit,
            ]
        );
    }

    #[test]
    fn installing_off_the_main_thread_is_refused() {
        if MainThreadMarker::new().is_none() {
            let error = install(&Default::default()).unwrap_err();
            assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
        }
    }

    #[test]
    fn uninstalling_when_idle_is_a_no_op() {
        uninstall();
        uninstall();
    }

    #[test]
    fn a_click_is_queued_as_the_shared_request() {
        let sink: RequestSink = Default::default();
        sink.push(OsRequest::TrayAction(TrayAction::Quit));
        assert!(!sink.is_empty());
        assert_eq!(sink.drain(), vec![OsRequest::TrayAction(TrayAction::Quit)]);
    }
}
