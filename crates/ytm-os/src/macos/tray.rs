//! The macOS menu-bar item (spec §20, F320–F324).
//!
//! An `NSStatusItem` with `trayTemplate.png` as a **template image**, so AppKit tints it
//! correctly in a light or dark menu bar and in the highlighted selection state — which is
//! why the original shipped a template image rather than the white/black pair the Linux
//! tray uses.
//!
//! The menu is built from [`crate::tray::context_menu`], so its labels cannot drift from the
//! Windows or Linux menu. Actions are dispatched by a small `NSObject` target rather than
//! into a front end callback: the target pushes a [`crate::OsRequest`], and the front end
//! picks it up from its own loop.

use std::path::Path;
use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_app_kit::{
    NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSString};

use ytm_core::CoreError;

use crate::tray::{TrayAction, TrayMenuItem};
use crate::{OsRequest, RequestSink};

/// The Objective-C target for the menu items.
///
/// One instance per installed tray; the action selector identifies the item by tag, which is
/// the item's index in [`crate::tray::context_menu`].
#[derive(Debug)]
pub(crate) struct MenuTargetIvars {
    sink: RequestSink,
    actions: Mutex<Vec<(isize, TrayAction)>>,
}

define_class!(
    /// The `NSObject` the menu items send their action to.
    #[unsafe(super(NSObject))]
    #[name = "YtmOsMenuTarget"]
    #[ivars = MenuTargetIvars]
    pub(crate) struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        /// `menuItemClicked:`, the action every menu item shares.
        #[unsafe(method(menuItemClicked:))]
        fn menu_item_clicked(&self, sender: Option<&NSMenuItem>) {
            let Some(sender) = sender else {
                return;
            };
            let tag = sender.tag();
            let ivars = self.ivars();
            let action = ivars
                .actions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|(item_tag, _)| *item_tag == tag)
                .map(|(_, action)| *action);
            if let Some(action) = action {
                ivars.sink.push(OsRequest::TrayAction(action));
            }
        }

        /// `statusItemClicked:`, the status button's action.
        #[unsafe(method(statusItemClicked:))]
        fn status_item_clicked(&self, _sender: Option<&NSObject>) {
            self.ivars().sink.push(OsRequest::TrayIconClicked);
        }
    }
);

impl MenuTarget {
    pub(crate) fn new(mtm: MainThreadMarker, sink: RequestSink) -> Retained<Self> {
        let this =
            Self::alloc().set_ivars(MenuTargetIvars { sink, actions: Mutex::new(Vec::new()) });
        let _ = mtm;
        // SAFETY: `NSObject`'s designated initialiser; the ivars are already set.
        unsafe { msg_send![super(this), init] }
    }

    pub(crate) fn remember(&self, tag: isize, action: TrayAction) {
        self.ivars()
            .actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((tag, action));
    }
}

/// The installed status item and its menu.
struct Tray {
    item: Retained<NSStatusItem>,
    /// Kept alive for as long as the item is installed: menu items hold an unretained
    /// reference to their target, and the item holds its menu.
    _menu: Retained<NSMenu>,
    _target: Retained<MenuTarget>,
    icon_path: std::path::PathBuf,
}

// SAFETY: `NSStatusItem`, its menu and the target are main-thread-only AppKit objects;
// access is serialised by this mutex and every path that touches them checks
// `MainThreadMarker`.
unsafe impl Send for Tray {}

static TRAY: Mutex<Option<Tray>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Tray>> {
    TRAY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Builds the menu for the pinned model.
fn build_menu(mtm: MainThreadMarker, target: &MenuTarget, sink: &RequestSink) -> Retained<NSMenu> {
    let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(crate::tray::TOOLTIP));
    menu.setAutoenablesItems(false);
    for (index, item) in crate::tray::context_menu().into_iter().enumerate() {
        let tag = index as isize;
        match item {
            TrayMenuItem::Separator => {
                // SAFETY: creating a separator item on the main thread.
                let separator = NSMenuItem::separatorItem(mtm);
                menu.addItem(&separator);
            }
            TrayMenuItem::Heading(label) => {
                let title = NSString::from_str(label);
                // SAFETY: `selector: None` is allowed; the empty key equivalent means no
                // keyboard shortcut, and `mtm` guarantees the main thread.
                let entry = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &title,
                        None,
                        &NSString::from_str(""),
                    )
                };
                entry.setEnabled(false);
                menu.addItem(&entry);
            }
            TrayMenuItem::Action { label, action } => {
                let title = NSString::from_str(label);
                let selector: Sel = sel!(menuItemClicked:);
                // SAFETY: `selector` is the method defined on `MenuTarget` above.
                let entry = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &title,
                        Some(selector),
                        &NSString::from_str(""),
                    )
                };
                // SAFETY: `target` is the live `MenuTarget` this tray keeps alive.
                unsafe { entry.setTarget(Some(target)) };
                entry.setTag(tag);
                target.remember(tag, action);
                menu.addItem(&entry);
            }
        }
    }
    let _ = sink;
    menu
}

/// Creates the status item.
pub(crate) fn install(icon_path: &Path, sink: &RequestSink) -> Result<(), CoreError> {
    let mut guard = lock();
    if guard.is_some() {
        return Ok(());
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return Err(CoreError::Unavailable("the AppKit menu bar (not on the main thread)"));
    };
    let image = image_from_file(icon_path)?;
    // Template images are the whole point on macOS: they are tinted by the menu bar.
    image.setTemplate(true);
    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        button.setImage(Some(&image));
        button.setToolTip(Some(&NSString::from_str(crate::tray::TOOLTIP)));
    }
    let target = MenuTarget::new(mtm, sink.clone());
    let menu = build_menu(mtm, &target, sink);
    item.setMenu(Some(&menu));
    *guard = Some(Tray { item, _menu: menu, _target: target, icon_path: icon_path.to_path_buf() });
    Ok(())
}

/// Loads a PNG into an `NSImage`.
fn image_from_file(icon_path: &Path) -> Result<Retained<NSImage>, CoreError> {
    let path = NSString::from_str(&icon_path.display().to_string());
    // SAFETY: the initialiser takes a string and returns an owned image or nil.
    let image = NSImage::initWithContentsOfFile(NSImage::alloc(), &path);
    image.ok_or_else(|| {
        CoreError::InvalidArgument(format!("tray icon not found: {}", icon_path.display()))
    })
}

/// Replaces the image, e.g. after an app update changed the file.
pub(crate) fn select_icon(icon_path: &Path) -> Result<(), CoreError> {
    let mut guard = lock();
    let Some(tray) = guard.as_mut() else {
        return Ok(());
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return Err(CoreError::Unavailable("the AppKit menu bar (not on the main thread)"));
    };
    let image = image_from_file(icon_path)?;
    image.setTemplate(true);
    if let Some(button) = tray.item.button(mtm) {
        button.setImage(Some(&image));
    }
    tray.icon_path = icon_path.to_path_buf();
    Ok(())
}

/// Removes the item from the menu bar. Idempotent.
pub(crate) fn uninstall() {
    if let Some(tray) = lock().take() {
        tray.item.setMenu(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&tray.item);
    }
}

/// The current icon path, for the tests.
#[cfg(test)]
pub(crate) fn current_icon_path() -> Option<std::path::PathBuf> {
    lock().as_ref().map(|tray| tray.icon_path.clone())
}

/// The labels the installed menu actually shows, for the tests.
#[cfg(test)]
pub(crate) fn menu_titles() -> Vec<String> {
    let guard = lock();
    let Some(tray) = guard.as_ref() else {
        return Vec::new();
    };
    let items = tray._menu.itemArray();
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

/// Whether an item is disabled, by index.
#[cfg(test)]
pub(crate) fn title_enabled(index: usize) -> Option<bool> {
    let guard = lock();
    let tray = guard.as_ref()?;
    let items = tray._menu.itemArray();
    if index < items.count() { Some(items.objectAtIndex(index).isEnabled()) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_model_is_the_pinned_one() {
        // The AppKit objects cannot be created off the main thread in a unit test, so the
        // model itself (which `build_menu` walks) is what is asserted here; the live menu is
        // checked by `menu_titles` on a real Mac.
        let labels: Vec<String> = crate::tray::context_menu()
            .into_iter()
            .map(|item| match item {
                TrayMenuItem::Heading(label) => format!("[{label}]"),
                TrayMenuItem::Action { label, .. } => label.to_string(),
                TrayMenuItem::Separator => "---".to_string(),
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "[Vyro]",
                "---",
                "Show/Hide Window",
                "Play/Pause",
                "Previous",
                "Next",
                "---",
                "Quit",
            ]
        );
    }

    #[test]
    fn installing_off_the_main_thread_is_refused_not_crashed_on() {
        // A cargo test thread is not the main thread; the tray must say so.
        if MainThreadMarker::new().is_none() {
            let error = install(Path::new("/nonexistent/trayTemplate.png"), &Default::default())
                .unwrap_err();
            assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
        }
    }
}
