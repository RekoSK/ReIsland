//! StatusNotifierItem (SNI) & DBusMenu system tray backend for ReIsland.
//!
//! Operates in two seamless modes over Session D-Bus:
//! - **Watcher + Host mode**: acquires `org.kde.StatusNotifierWatcher` when no other bar/watcher
//!   owns it, exports `/StatusNotifierWatcher`, and tracks registered tray apps directly.
//! - **Host client mode**: when another watcher already owns `org.kde.StatusNotifierWatcher`,
//!   registers `org.kde.StatusNotifierHost-{pid}`, syncs `RegisteredStatusNotifierItems`, and
//!   tracks live registrations, property updates, and removals.
//!
//! All D-Bus queries and interactions are asynchronous so a slow or frozen tray application
//! never stalls ReIsland's GTK/Cairo frame loop.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;

use gtk::gdk_pixbuf::{Colorspace, InterpType, Pixbuf};
use gtk::gio::{self, DBusConnection, RegistrationId, SignalSubscriptionId};
use gtk::glib::thread_guard::ThreadGuard;
use gtk::glib::{self, Variant};
use gtk::prelude::*;

const DBUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";

const ITEM_IFACE_KDE: &str = "org.kde.StatusNotifierItem";
const ITEM_IFACE_FDO: &str = "org.freedesktop.StatusNotifierItem";
const DBUSMENU_IFACE: &str = "com.canonical.dbusmenu";

/// Target pixel size when rasterizing tray icons (2x of 20px logical icon size for crisp HiDPI).
pub const TRAY_ICON_LOAD_PX: i32 = 40;
const DBUS_TIMEOUT_MS: i32 = 2_000;
const ABOUT_TO_SHOW_TIMEOUT_MS: i32 = 500;

const WATCHER_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierWatcher">
    <method name="RegisterStatusNotifierItem">
      <arg name="service" type="s" direction="in"/>
    </method>
    <method name="RegisterStatusNotifierHost">
      <arg name="service" type="s" direction="in"/>
    </method>
    <signal name="StatusNotifierItemRegistered">
      <arg name="service" type="s"/>
    </signal>
    <signal name="StatusNotifierItemUnregistered">
      <arg name="service" type="s"/>
    </signal>
    <signal name="StatusNotifierHostRegistered"/>
    <signal name="StatusNotifierHostUnregistered"/>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
    <property name="ProtocolVersion" type="i" access="read"/>
  </interface>
</node>
"#;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayStatus {
    Passive,
    #[default]
    Active,
    NeedsAttention,
}

impl TrayStatus {
    fn from_sni(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "passive" => Self::Passive,
            "needsattention" | "needs_attention" => Self::NeedsAttention,
            _ => Self::Active,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TrayItem {
    pub service_id: String,
    pub bus_name: String,
    pub object_path: String,
    pub interface: String,
    pub id: String,
    pub title: String,
    pub tooltip_title: String,
    pub tooltip_body: String,
    pub status: TrayStatus,
    pub item_is_menu: bool,
    pub menu_path: Option<String>,
    pub icon: Option<Pixbuf>,
    pub overlay_icon: Option<Pixbuf>,
    pub demo_kind: Option<DemoTrayKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoTrayKind {
    Chat,
    Music,
    Recorder,
    Sync,
    Keyboard,
}

impl TrayItem {
    pub fn display_name(&self) -> String {
        for candidate in [&self.tooltip_title, &self.title, &self.id] {
            let cleaned = strip_markup(candidate);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
        String::from("Tray App")
    }

    pub fn display_detail(&self) -> Option<String> {
        let detail = strip_markup(&self.tooltip_body);
        if detail.is_empty() {
            return None;
        }
        let name = self.display_name();
        if detail.eq_ignore_ascii_case(&name) {
            None
        } else {
            Some(detail)
        }
    }

    pub fn has_menu(&self) -> bool {
        self.menu_path.is_some()
    }

    pub fn demo_items() -> Vec<Self> {
        let mk = |id: &str,
                  title: &str,
                  detail: &str,
                  status: TrayStatus,
                  item_is_menu: bool,
                  kind: DemoTrayKind| {
            Self {
                service_id: format!("demo.{id}/StatusNotifierItem"),
                bus_name: format!("demo.{id}"),
                object_path: String::from("/StatusNotifierItem"),
                interface: String::from(ITEM_IFACE_KDE),
                id: String::from(id),
                title: String::from(title),
                tooltip_title: String::from(title),
                tooltip_body: String::from(detail),
                status,
                item_is_menu,
                menu_path: Some(String::from("/MenuBar")),
                icon: None,
                overlay_icon: None,
                demo_kind: Some(kind),
            }
        };
        vec![
            mk(
                "chat",
                "Messages",
                "2 unread messages",
                TrayStatus::NeedsAttention,
                false,
                DemoTrayKind::Chat,
            ),
            mk(
                "music",
                "Music Player",
                "Paused",
                TrayStatus::Active,
                false,
                DemoTrayKind::Music,
            ),
            mk(
                "recorder",
                "Screen Recorder",
                "Idle",
                TrayStatus::Active,
                false,
                DemoTrayKind::Recorder,
            ),
            mk(
                "sync",
                "Cloud Sync",
                "All files synced",
                TrayStatus::Active,
                true,
                DemoTrayKind::Sync,
            ),
            mk(
                "keyboard",
                "Keyboard · EN",
                "Input method",
                TrayStatus::Active,
                true,
                DemoTrayKind::Keyboard,
            ),
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayToggle {
    Checkmark(bool),
    Radio(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub is_separator: bool,
    pub toggle: Option<TrayToggle>,
    pub has_submenu: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuPage {
    pub service_id: String,
    pub item_title: String,
    pub parent_id: i32,
    pub title: String,
    pub items: Vec<TrayMenuItem>,
}

impl TrayMenuPage {
    pub fn demo_menu(service_id: &str, item_title: &str, parent_id: i32) -> Self {
        let (title, items) = if parent_id == 100 {
            (
                String::from("Status"),
                vec![
                    TrayMenuItem {
                        id: 101,
                        label: String::from("Online"),
                        enabled: true,
                        is_separator: false,
                        toggle: Some(TrayToggle::Radio(true)),
                        has_submenu: false,
                    },
                    TrayMenuItem {
                        id: 102,
                        label: String::from("Idle"),
                        enabled: true,
                        is_separator: false,
                        toggle: Some(TrayToggle::Radio(false)),
                        has_submenu: false,
                    },
                    TrayMenuItem {
                        id: 103,
                        label: String::from("Do Not Disturb"),
                        enabled: true,
                        is_separator: false,
                        toggle: Some(TrayToggle::Radio(false)),
                        has_submenu: false,
                    },
                ],
            )
        } else {
            (
                item_title.to_owned(),
                vec![
                    TrayMenuItem {
                        id: 1,
                        label: format!("Open {item_title}"),
                        enabled: true,
                        is_separator: false,
                        toggle: None,
                        has_submenu: false,
                    },
                    TrayMenuItem {
                        id: 100,
                        label: String::from("Status"),
                        enabled: true,
                        is_separator: false,
                        toggle: None,
                        has_submenu: true,
                    },
                    TrayMenuItem {
                        id: 2,
                        label: String::from("Mute Notifications"),
                        enabled: true,
                        is_separator: false,
                        toggle: Some(TrayToggle::Checkmark(false)),
                        has_submenu: false,
                    },
                    TrayMenuItem {
                        id: 3,
                        label: String::new(),
                        enabled: false,
                        is_separator: true,
                        toggle: None,
                        has_submenu: false,
                    },
                    TrayMenuItem {
                        id: 4,
                        label: format!("Quit {item_title}"),
                        enabled: true,
                        is_separator: false,
                        toggle: None,
                        has_submenu: false,
                    },
                ],
            )
        };
        Self {
            service_id: service_id.to_owned(),
            item_title: item_title.to_owned(),
            parent_id,
            title,
            items,
        }
    }
}

struct WatcherState {
    conn: DBusConnection,
    host_bus_name: String,
    is_watcher: Cell<bool>,
    watcher_reg: RefCell<Option<RegistrationId>>,
    registered_order: RefCell<Vec<String>>,
    registered_hosts: RefCell<HashSet<String>>,
    items: RefCell<HashMap<String, TrayItem>>,
    subs: RefCell<Vec<SignalSubscriptionId>>,
    on_change: Rc<dyn Fn(Vec<TrayItem>)>,
    on_error: Rc<dyn Fn(String)>,
}

pub struct TrayWatcher {
    state: Rc<WatcherState>,
}

impl TrayWatcher {
    pub fn start(
        conn: &DBusConnection,
        on_change: impl Fn(Vec<TrayItem>) + 'static,
        on_error: impl Fn(String) + 'static,
    ) -> Self {
        let host_bus_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
        let state = Rc::new(WatcherState {
            conn: conn.clone(),
            host_bus_name,
            is_watcher: Cell::new(false),
            watcher_reg: RefCell::new(None),
            registered_order: RefCell::new(Vec::new()),
            registered_hosts: RefCell::new(HashSet::new()),
            items: RefCell::new(HashMap::new()),
            subs: RefCell::new(Vec::new()),
            on_change: Rc::new(on_change),
            on_error: Rc::new(on_error),
        });

        state.setup_subscriptions();
        state.try_acquire_or_attach();

        Self { state }
    }

    pub fn activate(&self, service_id: &str, x: i32, y: i32) {
        let Some((bus, path, iface)) = self.item_target(service_id) else {
            return;
        };
        let state = Rc::clone(&self.state);
        glib::MainContext::default().spawn_local(async move {
            let res = state
                .conn
                .call_future(
                    Some(&bus),
                    &path,
                    &iface,
                    "Activate",
                    Some(&(x, y).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
            if res.is_err() {
                // Some apps implement SecondaryActivate or ContextMenu instead of Activate.
                let fallback = state
                    .conn
                    .call_future(
                        Some(&bus),
                        &path,
                        &iface,
                        "ContextMenu",
                        Some(&(x, y).to_variant()),
                        None,
                        gio::DBusCallFlags::NONE,
                        DBUS_TIMEOUT_MS,
                    )
                    .await;
                if fallback.is_err() {
                    (state.on_error)(String::from("Tray app did not respond"));
                }
            }
        });
    }

    pub fn secondary_activate(&self, service_id: &str, x: i32, y: i32) {
        let Some((bus, path, iface)) = self.item_target(service_id) else {
            return;
        };
        let state = Rc::clone(&self.state);
        glib::MainContext::default().spawn_local(async move {
            let res = state
                .conn
                .call_future(
                    Some(&bus),
                    &path,
                    &iface,
                    "SecondaryActivate",
                    Some(&(x, y).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
            if res.is_err() {
                (state.on_error)(String::from("Middle-click unsupported"));
            }
        });
    }

    pub fn context_menu(&self, service_id: &str, x: i32, y: i32) {
        let Some((bus, path, iface)) = self.item_target(service_id) else {
            return;
        };
        let state = Rc::clone(&self.state);
        glib::MainContext::default().spawn_local(async move {
            let res = state
                .conn
                .call_future(
                    Some(&bus),
                    &path,
                    &iface,
                    "ContextMenu",
                    Some(&(x, y).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
            if res.is_err() {
                (state.on_error)(String::from("Menu unavailable"));
            }
        });
    }

    pub fn scroll(&self, service_id: &str, delta: i32, horizontal: bool) {
        let Some((bus, path, iface)) = self.item_target(service_id) else {
            return;
        };
        let orientation = if horizontal { "horizontal" } else { "vertical" };
        let conn = self.state.conn.clone();
        glib::MainContext::default().spawn_local(async move {
            let _ = conn
                .call_future(
                    Some(&bus),
                    &path,
                    &iface,
                    "Scroll",
                    Some(&(delta, orientation).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
        });
    }

    pub fn fetch_menu(
        &self,
        service_id: &str,
        parent_id: i32,
        title: String,
        on_loaded: impl FnOnce(Result<TrayMenuPage, String>) + 'static,
    ) {
        let (bus, menu_path, item_title) = {
            let items = self.state.items.borrow();
            let Some(item) = items.get(service_id) else {
                on_loaded(Err(String::from("Tray app closed")));
                return;
            };
            let Some(menu_path) = item.menu_path.clone() else {
                on_loaded(Err(String::from("No menu available")));
                return;
            };
            (item.bus_name.clone(), menu_path, item.display_name())
        };
        let service_owned = service_id.to_owned();
        let conn = self.state.conn.clone();
        glib::MainContext::default().spawn_local(async move {
            // Ask app to refresh dynamic entries before fetching layout.
            let _ = conn
                .call_future(
                    Some(&bus),
                    &menu_path,
                    DBUSMENU_IFACE,
                    "AboutToShow",
                    Some(&(parent_id,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    ABOUT_TO_SHOW_TIMEOUT_MS,
                )
                .await;

            let empty_props: Vec<&str> = Vec::new();
            let reply = conn
                .call_future(
                    Some(&bus),
                    &menu_path,
                    DBUSMENU_IFACE,
                    "GetLayout",
                    Some(&(parent_id, 1i32, empty_props).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
            match reply {
                Ok(variant) => {
                    let items = parse_dbusmenu_layout(&variant);
                    on_loaded(Ok(TrayMenuPage {
                        service_id: service_owned,
                        item_title,
                        parent_id,
                        title,
                        items,
                    }));
                }
                Err(_) => on_loaded(Err(String::from("Could not load menu"))),
            }
        });
    }

    pub fn click_menu_item(&self, service_id: &str, item_id: i32) {
        let (bus, menu_path) = {
            let items = self.state.items.borrow();
            let Some(item) = items.get(service_id) else {
                return;
            };
            let Some(menu_path) = item.menu_path.clone() else {
                return;
            };
            (item.bus_name.clone(), menu_path)
        };
        let state = Rc::clone(&self.state);
        let timestamp = (glib::monotonic_time() / 1_000) as u32;
        glib::MainContext::default().spawn_local(async move {
            let empty_data = 0i32.to_variant();
            let res = state
                .conn
                .call_future(
                    Some(&bus),
                    &menu_path,
                    DBUSMENU_IFACE,
                    "Event",
                    Some(&(item_id, "clicked", empty_data, timestamp).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
            if res.is_err() {
                (state.on_error)(String::from("Menu action failed"));
            }
        });
    }

    fn item_target(&self, service_id: &str) -> Option<(String, String, String)> {
        let items = self.state.items.borrow();
        let item = items.get(service_id)?;
        Some((
            item.bus_name.clone(),
            item.object_path.clone(),
            item.interface.clone(),
        ))
    }
}

impl Drop for TrayWatcher {
    fn drop(&mut self) {
        for sub in self.state.subs.borrow_mut().drain(..) {
            self.state.conn.signal_unsubscribe(sub);
        }
        if let Some(reg) = self.state.watcher_reg.borrow_mut().take() {
            let _ = self.state.conn.unregister_object(reg);
        }
        if self.state.is_watcher.replace(false) {
            let _ = self.state.conn.call_sync(
                Some(DBUS_NAME),
                DBUS_PATH,
                DBUS_IFACE,
                "ReleaseName",
                Some(&(WATCHER_NAME,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                500,
                gio::Cancellable::NONE,
            );
        }
        let _ = self.state.conn.call_sync(
            Some(DBUS_NAME),
            DBUS_PATH,
            DBUS_IFACE,
            "ReleaseName",
            Some(&(self.state.host_bus_name.as_str(),).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        );
    }
}

impl WatcherState {
    fn setup_subscriptions(self: &Rc<Self>) {
        let mut subs = self.subs.borrow_mut();

        // 1. Track NameOwnerChanged for watcher handover & dead tray apps.
        let weak = Rc::downgrade(self);
        subs.push(self.conn.signal_subscribe(
            Some(DBUS_NAME),
            Some(DBUS_IFACE),
            Some("NameOwnerChanged"),
            Some(DBUS_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let Some((name, old_owner, new_owner)) =
                    params.get::<(String, String, String)>()
                else {
                    return;
                };
                state.handle_name_owner_changed(&name, &old_owner, &new_owner);
            },
        ));

        // 2. External StatusNotifierWatcher signals (when in host client mode).
        let weak = Rc::downgrade(self);
        subs.push(self.conn.signal_subscribe(
            Some(WATCHER_NAME),
            Some(WATCHER_IFACE),
            Some("StatusNotifierItemRegistered"),
            Some(WATCHER_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                if state.is_watcher.get() {
                    return;
                }
                if let Some((service_id,)) = params.get::<(String,)>() {
                    state.track_item(service_id);
                }
            },
        ));

        let weak = Rc::downgrade(self);
        subs.push(self.conn.signal_subscribe(
            Some(WATCHER_NAME),
            Some(WATCHER_IFACE),
            Some("StatusNotifierItemUnregistered"),
            Some(WATCHER_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                if state.is_watcher.get() {
                    return;
                }
                if let Some((service_id,)) = params.get::<(String,)>() {
                    state.untrack_item(&service_id);
                }
            },
        ));

        // 3. Live item update signals (NewIcon, NewTitle, NewToolTip, NewStatus, etc.).
        for iface in [ITEM_IFACE_KDE, ITEM_IFACE_FDO] {
            for signal in [
                "NewTitle",
                "NewIcon",
                "NewAttentionIcon",
                "NewOverlayIcon",
                "NewToolTip",
                "NewStatus",
            ] {
                let weak = Rc::downgrade(self);
                subs.push(self.conn.signal_subscribe(
                    None,
                    Some(iface),
                    Some(signal),
                    None,
                    None,
                    gio::DBusSignalFlags::NONE,
                    move |_, sender, obj_path, _, _, _| {
                        let Some(state) = weak.upgrade() else {
                            return;
                        };
                        if !sender.is_empty() {
                            state.refresh_matching_items(sender, obj_path);
                        }
                    },
                ));
            }
        }

        // 4. PropertiesChanged on StatusNotifierItem (some modern apps emit this).
        for iface_arg in [ITEM_IFACE_KDE, ITEM_IFACE_FDO] {
            let weak = Rc::downgrade(self);
            subs.push(self.conn.signal_subscribe(
                None,
                Some(PROPS_IFACE),
                Some("PropertiesChanged"),
                None,
                Some(iface_arg),
                gio::DBusSignalFlags::NONE,
                move |_, sender, obj_path, _, _, params| {
                    let Some(state) = weak.upgrade() else {
                        return;
                    };
                    let valid = params
                        .n_children()
                        .gt(&0)
                        && params
                            .child_value(0)
                            .str()
                            .is_some_and(|iface| iface == ITEM_IFACE_KDE || iface == ITEM_IFACE_FDO);
                    if valid && !sender.is_empty() {
                        state.refresh_matching_items(sender, obj_path);
                    }
                },
            ));
        }
    }

    fn try_acquire_or_attach(self: &Rc<Self>) {
        let state = Rc::clone(self);
        glib::MainContext::default().spawn_local(async move {
            // Always claim our own host name so watchers report IsStatusNotifierHostRegistered = true.
            let _ = request_name_flags_async(&state.conn, &state.host_bus_name, 0x4 /* DO_NOT_QUEUE */).await;

            // Try owning org.kde.StatusNotifierWatcher (ALLOW_REPLACEMENT | DO_NOT_QUEUE = 0x5).
            if let Ok(true) = request_name_flags_async(&state.conn, WATCHER_NAME, 0x1 | 0x4).await {
                if state.export_watcher_object() {
                    state.is_watcher.set(true);
                    state.registered_hosts
                        .borrow_mut()
                        .insert(state.host_bus_name.clone());
                    let _ = state.conn.emit_signal(
                        None,
                        WATCHER_PATH,
                        WATCHER_IFACE,
                        "StatusNotifierHostRegistered",
                        None,
                    );
                    return;
                }
            }

            // Another watcher already owns org.kde.StatusNotifierWatcher — attach as host client.
            state.attach_to_external_watcher();
        });
    }

    fn export_watcher_object(self: &Rc<Self>) -> bool {
        if self.watcher_reg.borrow().is_some() {
            return true;
        }
        let Ok(node) = gio::DBusNodeInfo::for_xml(WATCHER_XML) else {
            return false;
        };
        let Some(interface) = node.lookup_interface(WATCHER_IFACE) else {
            return false;
        };
        let weak_m = Mutex::new(ThreadGuard::new(Rc::downgrade(self)));
        let weak_p = Mutex::new(ThreadGuard::new(Rc::downgrade(self)));
        let reg = self.conn.register_object(
            WATCHER_PATH,
            &interface,
            move |_, sender, _, _, method, params, invocation| {
                let Some(state) = weak_m.lock().unwrap().get_ref().upgrade() else {
                    invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.Failed",
                        "Watcher exited",
                    );
                    return;
                };
                match method {
                    "RegisterStatusNotifierItem" => {
                        let Some((service,)) = params.get::<(String,)>() else {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.InvalidArgs",
                                "Expected service string",
                            );
                            return;
                        };
                        if let Some(canonical) = canonicalize_registration(&service, Some(sender)) {
                            let is_new = !state.registered_order.borrow().contains(&canonical);
                            state.track_item(canonical.clone());
                            if is_new {
                                let _ = state.conn.emit_signal(
                                    None,
                                    WATCHER_PATH,
                                    WATCHER_IFACE,
                                    "StatusNotifierItemRegistered",
                                    Some(&(canonical,).to_variant()),
                                );
                            }
                        }
                        invocation.return_value(None);
                    }
                    "RegisterStatusNotifierHost" => {
                        if let Some((host,)) = params.get::<(String,)>() {
                            if !host.trim().is_empty() {
                                let was_empty = state.registered_hosts.borrow().is_empty();
                                state.registered_hosts.borrow_mut().insert(host);
                                if was_empty {
                                    let _ = state.conn.emit_signal(
                                        None,
                                        WATCHER_PATH,
                                        WATCHER_IFACE,
                                        "StatusNotifierHostRegistered",
                                        None,
                                    );
                                }
                            }
                        }
                        invocation.return_value(None);
                    }
                    _ => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "Unknown method",
                    ),
                }
            },
            move |_, _, _, _, prop| {
                let Some(state) = weak_p.lock().unwrap().get_ref().upgrade() else {
                    return ().to_variant();
                };
                match prop {
                    "RegisteredStatusNotifierItems" => {
                        let list: Vec<String> = state.registered_order.borrow().clone();
                        list.to_variant()
                    }
                    "IsStatusNotifierHostRegistered" => true.to_variant(),
                    "ProtocolVersion" => 0i32.to_variant(),
                    _ => ().to_variant(),
                }
            },
            |_, _, _, _, _, _| false,
        );
        match reg {
            Ok(id) => {
                *self.watcher_reg.borrow_mut() = Some(id);
                true
            }
            Err(err) => {
                eprintln!("ReIsland: could not export StatusNotifierWatcher: {err}");
                false
            }
        }
    }

    fn attach_to_external_watcher(self: &Rc<Self>) {
        let state = Rc::clone(self);
        glib::MainContext::default().spawn_local(async move {
            let _ = state
                .conn
                .call_future(
                    Some(WATCHER_NAME),
                    WATCHER_PATH,
                    WATCHER_IFACE,
                    "RegisterStatusNotifierHost",
                    Some(&(state.host_bus_name.as_str(),).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;

            let reply = state
                .conn
                .call_future(
                    Some(WATCHER_NAME),
                    WATCHER_PATH,
                    PROPS_IFACE,
                    "Get",
                    Some(&(WATCHER_IFACE, "RegisteredStatusNotifierItems").to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await;
            if let Ok(variant) = reply {
                if let Some((boxed,)) = variant.get::<(Variant,)>() {
                    if let Some(items) = boxed.get::<Vec<String>>() {
                        for service_id in items {
                            state.track_item(service_id);
                        }
                    }
                }
            }
        });
    }

    fn handle_name_owner_changed(self: &Rc<Self>, name: &str, old_owner: &str, new_owner: &str) {
        if name == WATCHER_NAME {
            let my_unique = self.conn.unique_name().map(|s| s.to_string());
            if new_owner.is_empty() {
                if !self.is_watcher.get() {
                    self.try_acquire_or_attach();
                }
            } else if my_unique.as_deref() != Some(new_owner) {
                if self.is_watcher.replace(false) {
                    if let Some(reg) = self.watcher_reg.borrow_mut().take() {
                        let _ = self.conn.unregister_object(reg);
                    }
                }
                self.attach_to_external_watcher();
            }
            return;
        }

        if new_owner.is_empty() {
            let removed: Vec<String> = self
                .registered_order
                .borrow()
                .iter()
                .filter(|sid| {
                    parse_service_id(sid).is_some_and(|(bus, _)| {
                        bus == name || (!old_owner.is_empty() && bus == old_owner)
                    })
                })
                .cloned()
                .collect();
            for sid in removed {
                self.untrack_item(&sid);
                if self.is_watcher.get() {
                    let _ = self.conn.emit_signal(
                        None,
                        WATCHER_PATH,
                        WATCHER_IFACE,
                        "StatusNotifierItemUnregistered",
                        Some(&(sid,).to_variant()),
                    );
                }
            }

            if self.is_watcher.get() {
                let mut hosts = self.registered_hosts.borrow_mut();
                hosts.remove(name);
                if !old_owner.is_empty() {
                    hosts.remove(old_owner);
                }
            }
        }
    }

    fn track_item(self: &Rc<Self>, service_id: String) {
        if parse_service_id(&service_id).is_none() {
            return;
        }
        {
            let mut order = self.registered_order.borrow_mut();
            if !order.contains(&service_id) {
                order.push(service_id.clone());
            }
        }
        self.fetch_item_properties(service_id);
    }

    fn untrack_item(self: &Rc<Self>, service_id: &str) {
        self.registered_order
            .borrow_mut()
            .retain(|s| s != service_id);
        let removed = self.items.borrow_mut().remove(service_id).is_some();
        if removed {
            self.emit_snapshot();
        }
    }

    fn refresh_matching_items(self: &Rc<Self>, sender: &str, obj_path: &str) {
        let matching: Vec<String> = self
            .registered_order
            .borrow()
            .iter()
            .filter(|sid| {
                let Some((bus, path)) = parse_service_id(sid) else {
                    return false;
                };
                path == obj_path && (bus == sender || !bus.starts_with(':'))
            })
            .cloned()
            .collect();
        for sid in matching {
            self.fetch_item_properties(sid);
        }
    }

    fn fetch_item_properties(self: &Rc<Self>, service_id: String) {
        let Some((bus, path)) = parse_service_id(&service_id) else {
            return;
        };
        let bus = bus.to_owned();
        let path = path.to_owned();
        let state = Rc::clone(self);
        glib::MainContext::default().spawn_local(async move {
            let (iface, reply) = match state
                .conn
                .call_future(
                    Some(&bus),
                    &path,
                    PROPS_IFACE,
                    "GetAll",
                    Some(&(ITEM_IFACE_KDE,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    DBUS_TIMEOUT_MS,
                )
                .await
            {
                Ok(v) => (ITEM_IFACE_KDE, v),
                Err(_) => match state
                    .conn
                    .call_future(
                        Some(&bus),
                        &path,
                        PROPS_IFACE,
                        "GetAll",
                        Some(&(ITEM_IFACE_FDO,).to_variant()),
                        None,
                        gio::DBusCallFlags::NONE,
                        DBUS_TIMEOUT_MS,
                    )
                    .await
                {
                    Ok(v) => (ITEM_IFACE_FDO, v),
                    Err(_) => return,
                },
            };

            // Item may have been unregistered while the async D-Bus call was in flight.
            if !state.registered_order.borrow().contains(&service_id) {
                return;
            }
            if let Some(item) = parse_item_properties(&service_id, &bus, &path, iface, &reply) {
                state.items.borrow_mut().insert(service_id, item);
                state.emit_snapshot();
            }
        });
    }

    fn emit_snapshot(&self) {
        let order = self.registered_order.borrow();
        let items = self.items.borrow();
        let visible: Vec<TrayItem> = order
            .iter()
            .filter_map(|sid| items.get(sid))
            .filter(|item| item.status != TrayStatus::Passive)
            .cloned()
            .collect();
        (self.on_change)(visible);
    }
}

async fn request_name_flags_async(
    conn: &DBusConnection,
    name: &str,
    flags: u32,
) -> Result<bool, glib::Error> {
    let reply = conn
        .call_future(
            Some(DBUS_NAME),
            DBUS_PATH,
            DBUS_IFACE,
            "RequestName",
            Some(&(name, flags).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2_000,
        )
        .await?;
    // DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER (1) or ALREADY_OWNER (4)
    Ok(matches!(reply.get::<(u32,)>(), Some((1 | 4,))))
}

/// Canonicalize `RegisterStatusNotifierItem(service)` using D-Bus `sender`.
pub fn canonicalize_registration(service: &str, sender: Option<&str>) -> Option<String> {
    let trimmed = service.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        let bus = sender?.trim();
        if bus.is_empty() {
            return None;
        }
        Some(format!("{bus}{trimmed}"))
    } else if trimmed.contains('/') {
        Some(trimmed.to_owned())
    } else {
        Some(format!("{trimmed}/StatusNotifierItem"))
    }
}

/// Split canonical `"bus_name/object/path"` into `(bus_name, object_path)`.
pub fn parse_service_id(service_id: &str) -> Option<(&str, &str)> {
    let trimmed = service_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(idx) = trimmed.find('/') {
        let bus = &trimmed[..idx];
        let path = &trimmed[idx..];
        if bus.is_empty() {
            None
        } else {
            Some((bus, path))
        }
    } else {
        Some((trimmed, "/StatusNotifierItem"))
    }
}

fn unbox_variant(mut v: Variant) -> Variant {
    while v.type_().as_str() == "v" && v.n_children() == 1 {
        v = v.child_value(0);
    }
    v
}

fn parse_vardict(variant: &Variant) -> HashMap<String, Variant> {
    let dict = unbox_variant(variant.clone());
    let mut map = HashMap::new();
    for i in 0..dict.n_children() {
        let entry = dict.child_value(i);
        if entry.n_children() == 2 {
            if let Some(key) = entry.child_value(0).str() {
                let val = unbox_variant(entry.child_value(1));
                map.insert(key.to_owned(), val);
            }
        }
    }
    map
}

fn get_string(props: &HashMap<String, Variant>, key: &str) -> String {
    props
        .get(key)
        .and_then(|v| v.str())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn get_bool(props: &HashMap<String, Variant>, key: &str, default: bool) -> bool {
    props.get(key).and_then(|v| v.get::<bool>()).unwrap_or(default)
}

fn get_i32(props: &HashMap<String, Variant>, key: &str, default: i32) -> i32 {
    props.get(key).and_then(|v| v.get::<i32>()).unwrap_or(default)
}

fn parse_tooltip(props: &HashMap<String, Variant>) -> (String, String) {
    let Some(tt) = props.get("ToolTip") else {
        return (String::new(), String::new());
    };
    if tt.n_children() >= 4 {
        let title = tt.child_value(2).str().unwrap_or_default().to_owned();
        let body = tt.child_value(3).str().unwrap_or_default().to_owned();
        return (title, body);
    }
    (String::new(), String::new())
}

#[derive(Debug, PartialEq, Eq)]
struct RawPixmap {
    width: i32,
    height: i32,
    argb: Vec<u8>,
}

fn parse_pixmaps(variant: Option<&Variant>) -> Vec<RawPixmap> {
    let Some(v) = variant else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..v.n_children() {
        let entry = v.child_value(i);
        if entry.n_children() != 3 {
            continue;
        }
        let Some(width) = entry.child_value(0).get::<i32>() else {
            continue;
        };
        let Some(height) = entry.child_value(1).get::<i32>() else {
            continue;
        };
        if width <= 0 || height <= 0 || width > 2048 || height > 2048 {
            continue;
        }
        let Some(argb) = entry.child_value(2).get::<Vec<u8>>() else {
            continue;
        };
        let expected = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if argb.len() == expected {
            out.push(RawPixmap {
                width,
                height,
                argb,
            });
        }
    }
    out
}

fn select_best_pixmap(pixmaps: &[RawPixmap], target_px: i32) -> Option<&RawPixmap> {
    if pixmaps.is_empty() {
        return None;
    }
    // Prefer the smallest pixmap >= target_px; otherwise fall back to the largest available.
    pixmaps
        .iter()
        .filter(|p| p.width.max(p.height) >= target_px)
        .min_by_key(|p| p.width.max(p.height))
        .or_else(|| pixmaps.iter().max_by_key(|p| p.width.max(p.height)))
}

/// Convert SNI big-endian ARGB (`[A, R, G, B]`) pixel bytes into RGBA (`[R, G, B, A]`).
pub fn argb_be_to_rgba(argb: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(argb.len());
    for px in argb.chunks_exact(4) {
        rgba.push(px[1]);
        rgba.push(px[2]);
        rgba.push(px[3]);
        rgba.push(px[0]);
    }
    rgba
}

fn pixbuf_from_sni_pixmaps(pixmaps: &[RawPixmap], target_px: i32) -> Option<Pixbuf> {
    let best = select_best_pixmap(pixmaps, target_px)?;
    let rgba = argb_be_to_rgba(&best.argb);
    let pb = Pixbuf::from_bytes(
        &glib::Bytes::from_owned(rgba),
        Colorspace::Rgb,
        true,
        8,
        best.width,
        best.height,
        best.width * 4,
    );
    scale_pixbuf_fit(pb, target_px)
}

fn scale_pixbuf_fit(pb: Pixbuf, target_px: i32) -> Option<Pixbuf> {
    let w = pb.width();
    let h = pb.height();
    if w <= 0 || h <= 0 {
        return None;
    }
    if w <= target_px && h <= target_px {
        return Some(pb);
    }
    let scale = f64::from(target_px) / f64::from(w.max(h));
    let nw = (f64::from(w) * scale).round().max(1.0) as i32;
    let nh = (f64::from(h) * scale).round().max(1.0) as i32;
    pb.scale_simple(nw, nh, InterpType::Bilinear)
}

fn load_pixbuf_file(path: &Path, target_px: i32) -> Option<Pixbuf> {
    if !path.is_file() {
        return None;
    }
    Pixbuf::from_file_at_scale(path, target_px, target_px, true)
        .ok()
        .or_else(|| Pixbuf::from_file(path).ok().and_then(|p| scale_pixbuf_fit(p, target_px)))
}

fn load_icon_from_theme_path(dir: &Path, icon_name: &str, target_px: i32) -> Option<Pixbuf> {
    if !dir.is_dir() {
        return None;
    }
    // 1. Direct file lookup inside IconThemePath (common for Electron/AppImage/Steam).
    let direct_candidates = [
        dir.join(icon_name),
        dir.join(format!("{icon_name}.svg")),
        dir.join(format!("{icon_name}.png")),
        dir.join(format!("{icon_name}.xpm")),
    ];
    for path in &direct_candidates {
        if let Some(pb) = load_pixbuf_file(path, target_px) {
            return Some(pb);
        }
    }

    // 2. Freedesktop theme directory hierarchy inside IconThemePath.
    if gtk::is_initialized() {
        let custom = gtk::IconTheme::new();
        custom.prepend_search_path(dir);
        if let Ok(Some(pb)) = custom.load_icon(icon_name, target_px, gtk::IconLookupFlags::FORCE_SIZE)
        {
            return Some(pb);
        }
    }

    // 3. Common hicolor subdirectories when no index.theme exists.
    for sub in [
        "hicolor/scalable/apps",
        "hicolor/48x48/apps",
        "hicolor/32x32/apps",
        "hicolor/24x24/apps",
        "hicolor/22x22/apps",
        "hicolor/16x16/apps",
        "scalable/apps",
        "48x48/apps",
        "32x32/apps",
    ] {
        let base = dir.join(sub);
        for ext in ["svg", "png"] {
            let p: PathBuf = base.join(format!("{icon_name}.{ext}"));
            if let Some(pb) = load_pixbuf_file(&p, target_px) {
                return Some(pb);
            }
        }
    }
    None
}

fn resolve_icon(
    icon_name: &str,
    icon_theme_path: &str,
    pixmaps: &[RawPixmap],
    fallback_id: &str,
    target_px: i32,
) -> Option<Pixbuf> {
    let name = icon_name.trim();
    if !name.is_empty() {
        let as_path = Path::new(name);
        if as_path.is_absolute() {
            if let Some(pb) = load_pixbuf_file(as_path, target_px) {
                return Some(pb);
            }
        }
        let theme_dir = icon_theme_path.trim();
        if !theme_dir.is_empty() {
            if let Some(pb) = load_icon_from_theme_path(Path::new(theme_dir), name, target_px) {
                return Some(pb);
            }
        }
        if gtk::is_initialized() {
            if let Some(theme) = gtk::IconTheme::default() {
                if let Ok(Some(pb)) =
                    theme.load_icon(name, target_px, gtk::IconLookupFlags::FORCE_SIZE)
                {
                    return Some(pb);
                }
                let lower = name.to_ascii_lowercase();
                if lower != name {
                    if let Ok(Some(pb)) =
                        theme.load_icon(&lower, target_px, gtk::IconLookupFlags::FORCE_SIZE)
                    {
                        return Some(pb);
                    }
                }
            }
        }
    }

    if let Some(pb) = pixbuf_from_sni_pixmaps(pixmaps, target_px) {
        return Some(pb);
    }

    let id = fallback_id.trim();
    if !id.is_empty() && gtk::is_initialized() {
        if let Some(theme) = gtk::IconTheme::default() {
            for cand in [id.to_owned(), id.to_ascii_lowercase()] {
                if let Ok(Some(pb)) =
                    theme.load_icon(&cand, target_px, gtk::IconLookupFlags::FORCE_SIZE)
                {
                    return Some(pb);
                }
                let desktop = if cand.ends_with(".desktop") {
                    cand
                } else {
                    format!("{cand}.desktop")
                };
                if let Some(app_info) = gio::DesktopAppInfo::new(&desktop) {
                    if let Some(gicon) = app_info.icon() {
                        if let Some(info) = theme.lookup_by_gicon(
                            &gicon,
                            target_px,
                            gtk::IconLookupFlags::FORCE_SIZE,
                        ) {
                            if let Ok(pb) = info.load_icon() {
                                return Some(pb);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn parse_item_properties(
    service_id: &str,
    bus_name: &str,
    object_path: &str,
    interface: &str,
    reply: &Variant,
) -> Option<TrayItem> {
    if reply.n_children() == 0 {
        return None;
    }
    let props = parse_vardict(&reply.child_value(0));

    let id = get_string(&props, "Id");
    let title = get_string(&props, "Title");
    let (tooltip_title, tooltip_body) = parse_tooltip(&props);
    let status = TrayStatus::from_sni(&get_string(&props, "Status"));
    let item_is_menu = get_bool(&props, "ItemIsMenu", false);
    let menu_raw = get_string(&props, "Menu");
    let menu_path = (!menu_raw.is_empty() && menu_raw != "/NO_DBUSMENU").then_some(menu_raw);

    let icon_theme_path = get_string(&props, "IconThemePath");
    let icon_name = get_string(&props, "IconName");
    let icon_pixmaps = parse_pixmaps(props.get("IconPixmap"));
    let att_icon_name = get_string(&props, "AttentionIconName");
    let att_pixmaps = parse_pixmaps(props.get("AttentionIconPixmap"));
    let overlay_name = get_string(&props, "OverlayIconName");
    let overlay_pixmaps = parse_pixmaps(props.get("OverlayIconPixmap"));

    let icon = if status == TrayStatus::NeedsAttention
        && (!att_icon_name.is_empty() || !att_pixmaps.is_empty())
    {
        resolve_icon(
            &att_icon_name,
            &icon_theme_path,
            &att_pixmaps,
            &id,
            TRAY_ICON_LOAD_PX,
        )
        .or_else(|| {
            resolve_icon(
                &icon_name,
                &icon_theme_path,
                &icon_pixmaps,
                &id,
                TRAY_ICON_LOAD_PX,
            )
        })
    } else {
        resolve_icon(
            &icon_name,
            &icon_theme_path,
            &icon_pixmaps,
            &id,
            TRAY_ICON_LOAD_PX,
        )
    };

    let overlay_icon = if !overlay_name.is_empty() || !overlay_pixmaps.is_empty() {
        resolve_icon(&overlay_name, &icon_theme_path, &overlay_pixmaps, "", 18)
    } else {
        None
    };

    Some(TrayItem {
        service_id: service_id.to_owned(),
        bus_name: bus_name.to_owned(),
        object_path: object_path.to_owned(),
        interface: interface.to_owned(),
        id,
        title,
        tooltip_title,
        tooltip_body,
        status,
        item_is_menu,
        menu_path,
        icon,
        overlay_icon,
        demo_kind: None,
    })
}

/// Parse `com.canonical.dbusmenu.GetLayout` return tuple `(u, (ia{sv}av))`.
pub fn parse_dbusmenu_layout(reply: &Variant) -> Vec<TrayMenuItem> {
    if reply.n_children() < 2 {
        return Vec::new();
    }
    let root = reply.child_value(1);
    if root.n_children() < 3 {
        return Vec::new();
    }
    let children = root.child_value(2);
    let mut raw_items = Vec::new();
    for i in 0..children.n_children() {
        let node = unbox_variant(children.child_value(i));
        if node.n_children() < 3 {
            continue;
        }
        let Some(id) = node.child_value(0).get::<i32>() else {
            continue;
        };
        let props = parse_vardict(&node.child_value(1));
        if !get_bool(&props, "visible", true) {
            continue;
        }
        let kind = get_string(&props, "type");
        let is_separator = kind == "separator";
        let enabled = !is_separator && get_bool(&props, "enabled", true);
        let label = strip_mnemonic(&get_string(&props, "label"));
        if !is_separator && label.trim().is_empty() {
            continue;
        }
        let toggle = match get_string(&props, "toggle-type").as_str() {
            "checkmark" => Some(TrayToggle::Checkmark(get_i32(&props, "toggle-state", 0) == 1)),
            "radio" => Some(TrayToggle::Radio(get_i32(&props, "toggle-state", 0) == 1)),
            _ => None,
        };
        let has_submenu = get_string(&props, "children-display") == "submenu"
            || node.child_value(2).n_children() > 0;
        raw_items.push(TrayMenuItem {
            id,
            label,
            enabled,
            is_separator,
            toggle,
            has_submenu,
        });
    }
    normalize_menu_separators(raw_items)
}

fn normalize_menu_separators(items: Vec<TrayMenuItem>) -> Vec<TrayMenuItem> {
    let mut out: Vec<TrayMenuItem> = Vec::with_capacity(items.len());
    for item in items {
        if item.is_separator
            && (out.is_empty() || out.last().is_some_and(|prev| prev.is_separator))
        {
            continue;
        }
        out.push(item);
    }
    while out.last().is_some_and(|last| last.is_separator) {
        out.pop();
    }
    out
}

/// Remove GTK/Qt mnemonic underscores (`_Quit` -> `Quit`, `Save__As` -> `Save_As`).
pub fn strip_mnemonic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_owned()
}

/// Strip simple HTML/Qt rich-text tags from SNI tooltips and collapse whitespace.
pub fn strip_markup(raw: &str) -> String {
    let mut plain = String::with_capacity(raw.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in raw.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag_buf.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let tag = tag_buf.trim().to_ascii_lowercase();
                if tag == "br" || tag == "br/" || tag == "br /" || tag == "/p" {
                    plain.push_str(" · ");
                }
            }
            _ if in_tag => tag_buf.push(ch),
            '\n' | '\r' | '\t' => plain.push(' '),
            _ => plain.push(ch),
        }
    }
    let decoded = plain
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");
    let collapsed = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_matches(|c: char| c == '·' || c.is_whitespace())
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_and_parses_sni_service_ids() {
        assert_eq!(
            canonicalize_registration("/org/ayatana/NotificationItem/chat1", Some(":1.42")),
            Some(String::from(":1.42/org/ayatana/NotificationItem/chat1"))
        );
        assert_eq!(
            canonicalize_registration("org.kde.StatusNotifierItem-123-1", Some(":1.42")),
            Some(String::from("org.kde.StatusNotifierItem-123-1/StatusNotifierItem"))
        );
        assert_eq!(
            canonicalize_registration(":1.88/StatusNotifierItem", Some(":1.88")),
            Some(String::from(":1.88/StatusNotifierItem"))
        );
        assert_eq!(canonicalize_registration("  ", Some(":1.42")), None);

        assert_eq!(
            parse_service_id(":1.42/org/ayatana/NotificationItem/chat1"),
            Some((":1.42", "/org/ayatana/NotificationItem/chat1"))
        );
        assert_eq!(
            parse_service_id(":1.99"),
            Some((":1.99", "/StatusNotifierItem"))
        );
        assert_eq!(parse_service_id("/missing-bus"), None);
    }

    #[test]
    fn converts_big_endian_argb_to_rgba_and_picks_best_pixmap_size() {
        // Two pixels: opaque red (A=255, R=200, G=10, B=20) and half-blue (A=128, R=0, G=30, B=240).
        let argb = [255, 200, 10, 20, 128, 0, 30, 240];
        assert_eq!(argb_be_to_rgba(&argb), vec![200, 10, 20, 255, 0, 30, 240, 128]);

        let mk = |side: i32| RawPixmap {
            width: side,
            height: side,
            argb: vec![0; (side * side * 4) as usize],
        };
        let list = [mk(16), mk(24), mk(48), mk(128)];
        assert_eq!(select_best_pixmap(&list, 40).unwrap().width, 48);

        let small = [mk(16), mk(22)];
        assert_eq!(select_best_pixmap(&small, 40).unwrap().width, 22);
    }

    #[test]
    fn strips_mnemonics_and_qt_tooltip_markup_cleanly() {
        assert_eq!(strip_mnemonic("_Quit"), "Quit");
        assert_eq!(strip_mnemonic("Save _As..."), "Save As...");
        assert_eq!(strip_mnemonic("Open__Folder"), "Open_Folder");
        assert_eq!(
            strip_markup("<b>Screen Recorder</b><br/>Recording &amp; streaming"),
            "Screen Recorder · Recording & streaming"
        );
        assert_eq!(strip_markup("<qt>Cloud Sync</qt>"), "Cloud Sync");
    }

    #[test]
    fn parses_dbusmenu_layout_and_normalizes_separators() {
        let mk_entry = |id: i32, pairs: Vec<(&str, Variant)>, children: Vec<Variant>| -> Variant {
            let dict: HashMap<String, Variant> = pairs
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect();
            (id, dict, children).to_variant().to_variant()
        };

        let children = vec![
            mk_entry(1, vec![("type", "separator".to_variant())], vec![]), // leading sep dropped
            mk_entry(2, vec![("label", "_Open".to_variant())], vec![]),
            mk_entry(
                3,
                vec![
                    ("label", "Hidden".to_variant()),
                    ("visible", false.to_variant()),
                ],
                vec![],
            ),
            mk_entry(4, vec![("type", "separator".to_variant())], vec![]),
            mk_entry(5, vec![("type", "separator".to_variant())], vec![]), // duplicate sep dropped
            mk_entry(
                6,
                vec![
                    ("label", "Mute".to_variant()),
                    ("toggle-type", "checkmark".to_variant()),
                    ("toggle-state", 1i32.to_variant()),
                ],
                vec![],
            ),
            mk_entry(
                7,
                vec![
                    ("label", "Status".to_variant()),
                    ("children-display", "submenu".to_variant()),
                ],
                vec![],
            ),
            mk_entry(8, vec![("type", "separator".to_variant())], vec![]), // trailing sep dropped
        ];
        let root_dict: HashMap<String, Variant> = HashMap::new();
        let reply = (1u32, (0i32, root_dict, children)).to_variant();

        let parsed = parse_dbusmenu_layout(&reply);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].label, "Open");
        assert!(parsed[1].is_separator);
        assert_eq!(parsed[2].label, "Mute");
        assert_eq!(parsed[2].toggle, Some(TrayToggle::Checkmark(true)));
        assert_eq!(parsed[3].label, "Status");
        assert!(parsed[3].has_submenu);
    }

    #[test]
    fn parses_sni_menu_object_path_property() {
        let menu_path = Variant::parse(Some(glib::VariantTy::OBJECT_PATH), "'/MenuBar'").unwrap();
        let mut props: HashMap<String, Variant> = HashMap::new();
        props.insert(String::from("Id"), "chat".to_variant());
        props.insert(String::from("Title"), "Messages".to_variant());
        props.insert(String::from("Status"), "Active".to_variant());
        props.insert(String::from("Menu"), menu_path);
        let reply = (props,).to_variant();

        let item = parse_item_properties(
            ":1.42/StatusNotifierItem",
            ":1.42",
            "/StatusNotifierItem",
            ITEM_IFACE_KDE,
            &reply,
        )
        .unwrap();
        assert_eq!(item.menu_path.as_deref(), Some("/MenuBar"));
        assert!(item.has_menu());
    }

    #[test]
    fn demo_tray_items_and_menus_use_fictional_entries_without_brand_names() {
        let forbidden = ["discord", "steam", "obs", "nextcloud", "fcitx"];
        let assert_generic = |field: &str, value: &str| {
            let lower = value.to_ascii_lowercase();
            for brand in forbidden {
                assert!(
                    !lower.contains(brand),
                    "{field} unexpectedly contained branded placeholder {brand:?}: {value:?}"
                );
            }
        };

        let items = TrayItem::demo_items();
        assert_eq!(items.len(), 5);
        assert!(items.iter().any(|i| i.status == TrayStatus::NeedsAttention));
        assert!(items.iter().any(|i| i.status == TrayStatus::Active));
        assert!(items.iter().all(|i| i.has_menu() && i.demo_kind.is_some()));

        for item in &items {
            assert_generic("service_id", &item.service_id);
            assert_generic("bus_name", &item.bus_name);
            assert_generic("id", &item.id);
            assert_generic("title", &item.title);
            assert_generic("tooltip_title", &item.tooltip_title);
            assert_generic("tooltip_body", &item.tooltip_body);

            for parent_id in [0, 100] {
                let page = TrayMenuPage::demo_menu(&item.service_id, &item.display_name(), parent_id);
                assert_generic("menu.service_id", &page.service_id);
                assert_generic("menu.item_title", &page.item_title);
                assert_generic("menu.title", &page.title);
                for entry in &page.items {
                    assert_generic("menu.item.label", &entry.label);
                }
            }
        }
    }
}
