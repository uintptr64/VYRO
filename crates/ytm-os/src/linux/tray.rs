//! The Linux system tray: a `StatusNotifierItem` plus a `com.canonical.dbusmenu` menu.
//!
//! Linux has no native tray API; the modern protocol is a D-Bus pair:
//!
//! * a `org.kde.StatusNotifierItem` object (the icon) that registers itself with the
//!   session's `org.kde.StatusNotifierWatcher`;
//! * a `com.canonical.dbusmenu` object with the menu layout.
//!
//! Both are exported here, over the same `zbus` connection, so the labels and actions are
//! exactly the ones in [`crate::tray::context_menu`] — built from that function, not from
//! a second copy of the strings.
//!
//! The menu is read-only: it is static, so `GetLayout` always returns the same tree, and
//! a `clicked` event is turned into [`crate::OsRequest::TrayAction`] for the front end.
//! No session bus means no tray: [`install`] returns [`CoreError::Unavailable`].

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use ytm_core::CoreError;
use zbus::blocking::Connection;
use zbus::fdo::RequestNameFlags;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::linux::{dbus_error, session_bus};
#[cfg(test)]
use crate::tray::TrayAction;
use crate::tray::{TrayMenuItem, context_menu};
use crate::{OsRequest, RequestSink};

/// The interface name every applet looks for.
pub const SNI_INTERFACE: &str = "org.kde.StatusNotifierItem";
/// The object path the SNI spec fixes.
pub const SNI_PATH: &str = "/StatusNotifierItem";
/// The watcher's bus name.
pub const WATCHER_DESTINATION: &str = "org.kde.StatusNotifierWatcher";
/// The watcher's object path.
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
/// The menu's object path (the `Menu` property points here).
pub const MENU_PATH: &str = "/MenuBar";

/// The menu's root id, as the dbusmenu specification defines it.
pub const ROOT_ID: i32 = 0;

/// One entry with a stable dbusmenu id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    id: i32,
    item: TrayMenuItem,
}

/// The menu tree and the revision, shared by the menu interface and the updates.
#[derive(Debug)]
struct MenuState {
    entries: Vec<Entry>,
    revision: u32,
}

impl MenuState {
    fn from_spec() -> Self {
        // Separators need distinct ids too, so every entry gets one in order.
        let entries = (1..).zip(context_menu()).map(|(id, item)| Entry { id, item }).collect();
        Self { entries, revision: 1 }
    }

    fn entry(&self, id: i32) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == id)
    }
}

/// The shared half: the menu tree plus the request sink.
#[derive(Debug)]
struct Shared {
    menu: Mutex<MenuState>,
    sink: RequestSink,
}

impl Shared {
    fn lock_menu(&self) -> std::sync::MutexGuard<'_, MenuState> {
        self.menu.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Menu properties for one entry.
fn properties_for(item: &TrayMenuItem) -> HashMap<String, Value<'static>> {
    let mut properties: HashMap<String, Value<'static>> = HashMap::new();
    properties.insert("visible".into(), Value::from(true));
    match item {
        TrayMenuItem::Heading(label) => {
            properties.insert("type".into(), Value::from("standard"));
            properties.insert("label".into(), Value::from(*label));
            properties.insert("enabled".into(), Value::from(false));
        }
        TrayMenuItem::Action { label, .. } => {
            properties.insert("type".into(), Value::from("standard"));
            properties.insert("label".into(), Value::from(*label));
            properties.insert("enabled".into(), Value::from(true));
        }
        TrayMenuItem::Separator => {
            properties.insert("type".into(), Value::from("separator"));
            properties.insert("visible".into(), Value::from(true));
        }
    }
    properties
}

/// One `(ia{sv}av)` dbusmenu node: id, properties, children.
///
/// A named type rather than `zbus::zvariant::Structure`, because the interface macro needs
/// a `Type` and `Structure` is deliberately untyped until it is built from a tuple.
pub type MenuNode = (i32, HashMap<String, Value<'static>>, Vec<Value<'static>>);

/// A menu leaf: id and properties, no children.
fn leaf(id: i32, item: &TrayMenuItem) -> Value<'static> {
    let node: MenuNode = (id, properties_for(item), Vec::new());
    Value::from(node)
}

/// The full layout, as dbusmenu's `GetLayout` returns it: `(revision, node)`.
fn layout(state: &MenuState, parent_id: i32) -> (u32, MenuNode) {
    if parent_id != ROOT_ID {
        let node = match state.entry(parent_id) {
            Some(entry) => (parent_id, properties_for(&entry.item), Vec::new()),
            None => (parent_id, HashMap::new(), Vec::new()),
        };
        return (state.revision, node);
    }
    let children = state.entries.iter().map(|entry| leaf(entry.id, &entry.item)).collect();
    (state.revision, (parent_id, HashMap::new(), children))
}

/// The `com.canonical.dbusmenu` interface.
struct Menu {
    shared: Arc<Shared>,
}

#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    /// Version 3 of the dbusmenu protocol.
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    /// Text direction: the labels are Latin script, left to right.
    #[zbus(property)]
    fn text_direction(&self) -> String {
        "ltr".to_string()
    }

    /// Normal status.
    #[zbus(property)]
    fn status(&self) -> String {
        "normal".to_string()
    }

    /// No icon theme path for menu items.
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    /// `GetLayout(parentId, recursionDepth, propertyNames)` → `(revision, layout)`.
    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, MenuNode) {
        layout(&self.shared.lock_menu(), parent_id)
    }

    /// `GetGroupProperties(ids, propertyNames)` → `a(ia{sv})`.
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, HashMap<String, Value<'static>>)> {
        let state = self.shared.lock_menu();
        let selected: Vec<i32> =
            if ids.is_empty() { state.entries.iter().map(|entry| entry.id).collect() } else { ids };
        selected
            .into_iter()
            .filter_map(|id| {
                let entry = state.entry(id)?;
                Some((id, properties_for(&entry.item)))
            })
            .collect()
    }

    /// `GetProperty(id, name)` → `v`.
    fn get_property(&self, id: i32, name: String) -> Value<'static> {
        let state = self.shared.lock_menu();
        match state.entry(id) {
            Some(entry) => properties_for(&entry.item)
                .remove(&name)
                .unwrap_or_else(|| Value::from(String::new())),
            None => Value::from(String::new()),
        }
    }

    /// `Event(id, eventId, data, timestamp)`: only `clicked` does anything.
    fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
        if event_id != "clicked" {
            return;
        }
        let action = self.shared.lock_menu().entry(id).and_then(|entry| match &entry.item {
            TrayMenuItem::Action { action, .. } => Some(*action),
            _ => None,
        });
        if let Some(action) = action {
            self.shared.sink.push(OsRequest::TrayAction(action));
        }
    }

    /// `EventGroup(events)` → list of ids that were not understood.
    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        let mut unhandled = Vec::new();
        for (id, event_id, data, timestamp) in events {
            if event_id == "clicked" {
                self.event(id, event_id, data, timestamp);
            } else {
                unhandled.push(id);
            }
        }
        unhandled
    }

    /// The menu is static, so nothing ever needs to be built on demand.
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    /// See [`Menu::about_to_show`].
    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), ids)
    }
}

/// `(icon name, pixmaps, title, description)`, the SNI `ToolTip` structure.
pub type ToolTip = (String, Vec<Pixmap>, String, String);

/// One ARGB32 image: width, height, pixels.
pub type Pixmap = (i32, i32, Vec<u8>);

/// The icon and its metadata, changeable on a theme flip.
#[derive(Debug, Clone)]
struct IconInfo {
    theme_path: String,
    icon_name: String,
}

/// The `org.kde.StatusNotifierItem` interface.
struct StatusNotifierItem {
    shared: Arc<Shared>,
    icon: Arc<Mutex<IconInfo>>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    /// `ApplicationStatus`: always visible.
    #[zbus(property)]
    fn category(&self) -> String {
        "ApplicationStatus".to_string()
    }

    /// The application id.
    #[zbus(property)]
    fn id(&self) -> String {
        crate::single_instance::APP_ID.to_string()
    }

    /// The tray tooltip, verbatim.
    #[zbus(property)]
    fn title(&self) -> String {
        crate::tray::TOOLTIP.to_string()
    }

    /// Active: the icon is shown.
    #[zbus(property)]
    fn status(&self) -> String {
        "Active".to_string()
    }

    /// No window to associate with.
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    /// Directory holding the icon file.
    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        self.icon.lock().unwrap_or_else(PoisonError::into_inner).theme_path.clone()
    }

    /// File stem of the icon, e.g. `vyro_white`.
    #[zbus(property)]
    fn icon_name(&self) -> String {
        self.icon.lock().unwrap_or_else(PoisonError::into_inner).icon_name.clone()
    }

    /// ARGB pixmaps: empty, the theme path and name are used instead.
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    /// No overlay icon.
    #[zbus(property)]
    fn overlay_icon_name(&self) -> String {
        String::new()
    }

    /// No overlay icon.
    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    /// No attention icon.
    #[zbus(property)]
    fn attention_icon_name(&self) -> String {
        String::new()
    }

    /// No attention icon.
    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    /// No attention movie.
    #[zbus(property)]
    fn attention_movie_name(&self) -> String {
        String::new()
    }

    /// `(icon name, pixmaps, title, description)`.
    #[zbus(property)]
    fn tool_tip(&self) -> ToolTip {
        (self.icon_name(), Vec::new(), crate::tray::TOOLTIP.to_string(), String::new())
    }

    /// The icon opens the menu (there is no separate left-click action in the spec; the
    /// original's click showed the window, which `Activate` still does).
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    /// Path of the menu object.
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::try_from(MENU_PATH).expect("the menu path is a valid object path")
    }

    /// The host asks the app to show its own context menu; the `Menu` property means it
    /// does not have to, so this is accepted and ignored.
    fn context_menu(&self, _x: i32, _y: i32) {}

    /// Left click: the original showed and focused the main window (§20).
    fn activate(&self, _x: i32, _y: i32) {
        self.shared.sink.push(OsRequest::TrayIconClicked);
    }

    /// Middle click: nothing.
    fn secondary_activate(&self, _x: i32, _y: i32) {}

    /// Scroll on the icon: nothing.
    fn scroll(&self, _delta: i32, _orientation: String) {}
}

/// The running tray.
struct Tray {
    connection: Connection,
    icon: Arc<Mutex<IconInfo>>,
    bus_name: String,
}

static TRAY: Mutex<Option<Tray>> = Mutex::new(None);

fn lock_tray() -> std::sync::MutexGuard<'static, Option<Tray>> {
    TRAY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn icon_info(icon_path: &Path) -> IconInfo {
    IconInfo {
        theme_path: icon_path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
        icon_name: icon_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("vyro_white")
            .to_string(),
    }
}

/// Exports the tray objects and registers with the watcher.
pub(crate) fn install(icon_path: &Path, sink: &RequestSink) -> Result<(), CoreError> {
    let mut guard = lock_tray();
    if guard.is_some() {
        return Ok(());
    }
    if !icon_path.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "tray icon not found: {}",
            icon_path.display()
        )));
    }
    let connection = session_bus()?;
    let shared = Arc::new(Shared { menu: Mutex::new(MenuState::from_spec()), sink: sink.clone() });
    let icon = Arc::new(Mutex::new(icon_info(icon_path)));
    let item = StatusNotifierItem { shared: Arc::clone(&shared), icon: Arc::clone(&icon) };
    connection
        .object_server()
        .at(SNI_PATH, item)
        .map_err(|error| dbus_error("StatusNotifierItem object", error))?;
    connection
        .object_server()
        .at(MENU_PATH, Menu { shared: Arc::clone(&shared) })
        .map_err(|error| dbus_error("dbusmenu object", error))?;
    let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    connection
        .request_name_with_flags(bus_name.as_str(), RequestNameFlags::ReplaceExisting.into())
        .map_err(|error| dbus_error("StatusNotifierItem bus name", error))?;
    // Announce ourselves to the watcher. No watcher means no tray host is running
    // (a bare X session, a container, GNOME without the AppIndicator extension), which is
    // an honest `Unavailable` rather than an icon nobody will ever draw.
    let registered: Result<(), zbus::Error> = connection
        .call_method(
            Some(WATCHER_DESTINATION),
            WATCHER_PATH,
            Some(WATCHER_DESTINATION),
            "RegisterStatusNotifierItem",
            &(bus_name.as_str(),),
        )
        .map(|_| ());
    if let Err(error) = registered {
        let _ = connection.release_name(bus_name.as_str());
        return Err(match error {
            zbus::Error::MethodError(..) => {
                CoreError::Unavailable("system tray (StatusNotifierWatcher refused registration)")
            }
            _ => CoreError::Unavailable("system tray (no StatusNotifierWatcher on the bus)"),
        });
    }
    *guard = Some(Tray { connection, icon, bus_name });
    Ok(())
}

/// Re-reads the icon and tells the host the icon changed.
pub(crate) fn select_icon(icon_path: &Path) -> Result<(), CoreError> {
    if !icon_path.is_file() {
        return Err(CoreError::InvalidArgument(format!(
            "tray icon not found: {}",
            icon_path.display()
        )));
    }
    let guard = lock_tray();
    let Some(tray) = guard.as_ref() else {
        return Ok(());
    };
    let info = icon_info(icon_path);
    *tray.icon.lock().unwrap_or_else(PoisonError::into_inner) = info.clone();
    let mut changed: HashMap<String, Value<'static>> = HashMap::new();
    changed.insert("IconThemePath".into(), Value::from(info.theme_path));
    changed.insert("IconName".into(), Value::from(info.icon_name));
    tray.connection
        .emit_signal(
            None::<&str>,
            SNI_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(SNI_INTERFACE, changed, Vec::<String>::new()),
        )
        .map_err(|error| dbus_error("StatusNotifierItem PropertiesChanged", error))
}

/// Removes the tray objects and releases the bus name. Idempotent.
pub(crate) fn uninstall() {
    if let Some(tray) = lock_tray().take() {
        let _ = tray.connection.release_name(tray.bus_name.as_str());
    }
}

/// The current menu labels in order, read from the exported tree.
///
/// Used by the tests in `crates/ytm-os/tests/` so the D-Bus answer and the pinned menu
/// model are checked to agree.
#[cfg(test)]
fn menu_labels() -> Vec<String> {
    let state = MenuState::from_spec();
    state
        .entries
        .iter()
        .map(|entry| match &entry.item {
            TrayMenuItem::Heading(label) => format!("[{label}]"),
            TrayMenuItem::Action { label, .. } => (*label).to_string(),
            TrayMenuItem::Separator => "---".to_string(),
        })
        .collect()
}

/// The action a menu id means, for the tests and for future menu updates.
#[cfg(test)]
fn action_for_id(id: i32) -> Option<TrayAction> {
    MenuState::from_spec().entry(id).and_then(|entry| match &entry.item {
        TrayMenuItem::Action { action, .. } => Some(*action),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::context_menu;

    #[test]
    fn the_dbusmenu_tree_is_the_pinned_menu_in_order() {
        let labels = menu_labels();
        let expected: Vec<String> = context_menu()
            .iter()
            .map(|item| match item {
                TrayMenuItem::Heading(label) => format!("[{label}]"),
                TrayMenuItem::Action { label, .. } => (*label).to_string(),
                TrayMenuItem::Separator => "---".to_string(),
            })
            .collect();
        assert_eq!(labels, expected);
        assert_eq!(
            labels,
            vec![
                "[VYRO]",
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
    fn ids_start_after_the_root_and_map_to_actions() {
        assert_eq!(MenuState::from_spec().entry(ROOT_ID), None);
        assert_eq!(action_for_id(1), None, "the heading is not an action");
        assert_eq!(action_for_id(2), None, "the separator is not an action");
        assert_eq!(action_for_id(3), Some(TrayAction::ShowHideWindow));
        assert_eq!(action_for_id(4), Some(TrayAction::PlayPause));
        assert_eq!(action_for_id(5), Some(TrayAction::Previous));
        assert_eq!(action_for_id(6), Some(TrayAction::Next));
        assert_eq!(action_for_id(7), None);
        assert_eq!(action_for_id(8), Some(TrayAction::Quit));
        assert_eq!(action_for_id(99), None);
    }

    #[test]
    fn the_layout_has_eight_children_and_the_heading_is_disabled() {
        let state = MenuState::from_spec();
        let (revision, (id, properties, children)) = layout(&state, ROOT_ID);
        assert_eq!(revision, 1);
        assert_eq!(id, ROOT_ID);
        assert!(properties.is_empty());
        assert_eq!(children.len(), 8);
        let heading = properties_for(&TrayMenuItem::Heading("VYRO"));
        assert_eq!(heading.get("enabled"), Some(&Value::from(false)));
        let separator = properties_for(&TrayMenuItem::Separator);
        assert_eq!(separator.get("type"), Some(&Value::from("separator")));
        let action = properties_for(&TrayMenuItem::Action {
            label: "Play/Pause",
            action: TrayAction::PlayPause,
        });
        assert_eq!(action.get("enabled"), Some(&Value::from(true)));
        assert_eq!(action.get("label"), Some(&Value::from("Play/Pause")));
    }

    #[test]
    fn a_sub_layout_of_a_leaf_has_no_children_and_its_own_label() {
        let state = MenuState::from_spec();
        let (_, (id, properties, children)) = layout(&state, 4);
        assert_eq!(id, 4);
        assert!(children.is_empty());
        assert_eq!(properties.get("label"), Some(&Value::from("Play/Pause")));
        let (_, (id, properties, _)) = layout(&state, 999);
        assert_eq!(id, 999);
        assert!(properties.is_empty());
    }

    #[test]
    fn the_icon_info_is_the_file_stem_and_its_directory() {
        let info = icon_info(Path::new("/usr/share/icons/vyro_white.png"));
        assert_eq!(info.theme_path, "/usr/share/icons");
        assert_eq!(info.icon_name, "vyro_white");
        let bare = icon_info(Path::new("vyro_black.png"));
        assert_eq!(bare.icon_name, "vyro_black");
    }

    #[test]
    fn uninstalling_an_absent_tray_is_a_no_op() {
        uninstall();
        uninstall();
    }
}
