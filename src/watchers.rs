//! Event-driven system watchers for ReIsland compact status pills:
//! - System D-Bus (NetworkManager, BlueZ, UPower, PowerProfiles, UDisks2 removable drives)
//! - PipeWire/PulseAudio default sink volume, mute & output-device switching (`pactl subscribe`)
//! - Display & keyboard backlights + power_supply uevents (`udevadm monitor` + `inotify` + `POLLPRI`)
//! - Wayland clipboard copy previews (`wl-paste --watch`, honoring `CLIPBOARD_STATE=sensitive`)
//!
//! All watchers suppress startup spam, stay idle at 0% CPU when quiet, and clean up child
//! processes and D-Bus subscriptions deterministically on drop.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gtk::gio::{self, DBusConnection, SignalSubscriptionId};
use gtk::glib::{self, Variant};
use gtk::prelude::ToVariant;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::status::{ClipboardPreview, PowerProfile};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatcherEvent {
    RefreshRadios,
    RefreshBattery,
    PowerProfile(PowerProfile),
    Volume {
        percent: u16,
        muted: bool,
        sink_label: String,
    },
    AudioOutput {
        label: String,
        is_headphones: bool,
    },
    ScreenBrightness {
        percent: u8,
    },
    KeyboardBrightness {
        current: u32,
        max: u32,
    },
    UsbStorage {
        mounted: bool,
        label: String,
        size_hint: Option<String>,
    },
    Clipboard(ClipboardPreview),
}

pub struct Watchers {
    stop: Arc<AtomicBool>,
    child_pids: Arc<Mutex<Vec<u32>>>,
    hw_wake_fd: Option<Arc<std::os::fd::OwnedFd>>,
    threads: Vec<JoinHandle<()>>,
    dbus: Rc<RefCell<Option<SystemDbusWatcher>>>,
}

impl Watchers {
    pub fn start(on_event: impl Fn(WatcherEvent) + 'static) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<WatcherEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let child_pids: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
        // SAFETY: `eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC)` creates a fresh owned file descriptor;
        // if negative, handled gracefully without wrapping.
        let hw_wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        let hw_wake_fd = if hw_wake_fd >= 0 {
            // SAFETY: `hw_wake_fd` is a newly created valid owned file descriptor.
            Some(Arc::new(unsafe {
                <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(hw_wake_fd)
            }))
        } else {
            None
        };

        let dbus = Rc::new(RefCell::new(None));
        SystemDbusWatcher::start_async(tx.clone(), Rc::clone(&dbus));

        let mut threads = Vec::new();
        if let Some(h) = spawn_audio_watcher(tx.clone(), Arc::clone(&stop), Arc::clone(&child_pids))
        {
            threads.push(h);
        }
        if let Some(h) = spawn_backlight_watcher(
            tx.clone(),
            Arc::clone(&stop),
            Arc::clone(&child_pids),
            hw_wake_fd.clone(),
        ) {
            threads.push(h);
        }
        if let Some(h) = spawn_clipboard_watcher(tx, Arc::clone(&stop), Arc::clone(&child_pids)) {
            threads.push(h);
        }

        glib::MainContext::default().spawn_local(async move {
            while let Some(event) = rx.recv().await {
                on_event(event);
            }
        });

        Self {
            stop,
            child_pids,
            hw_wake_fd,
            threads,
            dbus,
        }
    }
}

impl Drop for Watchers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(ref wake_fd) = self.hw_wake_fd {
            let val: u64 = 1;
            // SAFETY: `wake_fd` is a valid open eventfd and `&val` points to an initialized 8-byte integer.
            unsafe {
                let _ = libc::write(wake_fd.as_raw_fd(), (&raw const val).cast(), std::mem::size_of::<u64>());
            }
        }
        self.dbus.borrow_mut().take();
        if let Ok(pids) = self.child_pids.lock() {
            for &pid in pids.iter() {
                // SAFETY: `pid` is a child PID registered by a spawned watcher child process.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
        let _ = std::mem::take(&mut self.threads);
    }
}

fn register_child_pid(pids: &Arc<Mutex<Vec<u32>>>, pid: u32) {
    if let Ok(mut guard) = pids.lock() {
        if !guard.contains(&pid) {
            guard.push(pid);
        }
    }
}

fn unregister_child_pid(pids: &Arc<Mutex<Vec<u32>>>, pid: u32) {
    if let Ok(mut guard) = pids.lock() {
        guard.retain(|&p| p != pid);
    }
}

fn terminate_child(child: &mut Child, pids: &Arc<Mutex<Vec<u32>>>) {
    let pid = child.id();
    let _ = child.kill();
    let _ = child.wait();
    unregister_child_pid(pids, pid);
}

// =========================================================================
// 1. System D-Bus Watcher (NM, BlueZ, UPower, PowerProfiles, UDisks2)
// =========================================================================

const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const OBJ_MGR_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
const NM_BUS: &str = "org.freedesktop.NetworkManager";
const BLUEZ_BUS: &str = "org.bluez";
const UPOWER_BUS: &str = "org.freedesktop.UPower";
const PP_NEW_BUS: &str = "org.freedesktop.UPower.PowerProfiles";
const PP_NEW_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const PP_OLD_BUS: &str = "net.hadess.PowerProfiles";
const PP_OLD_PATH: &str = "/net/hadess/PowerProfiles";
const UDISKS_BUS: &str = "org.freedesktop.UDisks2";
const UDISKS_ROOT: &str = "/org/freedesktop/UDisks2";

#[derive(Clone, Debug)]
struct UsbFsState {
    label: String,
    size_hint: Option<String>,
    mounted: bool,
}

struct SystemDbusWatcher {
    conn: DBusConnection,
    subs: Vec<SignalSubscriptionId>,
}

impl Drop for SystemDbusWatcher {
    fn drop(&mut self) {
        for sub in self.subs.drain(..) {
            self.conn.signal_unsubscribe(sub);
        }
    }
}

impl SystemDbusWatcher {
    fn start_async(
        tx: mpsc::UnboundedSender<WatcherEvent>,
        slot: Rc<RefCell<Option<Self>>>,
    ) {
        let weak_slot = Rc::downgrade(&slot);
        gio::bus_get(gio::BusType::System, gio::Cancellable::NONE, move |res| {
            let Some(slot) = weak_slot.upgrade() else {
                return;
            };
            if let Ok(conn) = res {
                *slot.borrow_mut() = Some(Self::connect(conn, tx));
            }
        });
    }

    fn connect(conn: gio::DBusConnection, tx: mpsc::UnboundedSender<WatcherEvent>) -> Self {
        let mut subs = Vec::new();

        // --- NetworkManager (#1 Wi-Fi / Ethernet) ---
        let tx_nm1 = tx.clone();
        subs.push(conn.signal_subscribe(
            Some(NM_BUS),
            Some("org.freedesktop.NetworkManager.Device"),
            Some("StateChanged"),
            None,
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, _| {
                let _ = tx_nm1.send(WatcherEvent::RefreshRadios);
            },
        ));
        let tx_nm2 = tx.clone();
        subs.push(conn.signal_subscribe(
            Some(NM_BUS),
            Some(PROPS_IFACE),
            Some("PropertiesChanged"),
            Some("/org/freedesktop/NetworkManager"),
            Some(NM_BUS),
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                if let Some(changed) = props_changed_dict(params, NM_BUS) {
                    if changed.contains_key("WirelessEnabled")
                        || changed.contains_key("PrimaryConnection")
                        || changed.contains_key("State")
                    {
                        let _ = tx_nm2.send(WatcherEvent::RefreshRadios);
                    }
                }
            },
        ));

        // --- BlueZ (#2 Bluetooth connect/disconnect/battery) ---
        for (bt_iface, bt_prop) in [
            ("org.bluez.Device1", "Connected"),
            ("org.bluez.Battery1", "Percentage"),
            ("org.bluez.Adapter1", "Powered"),
        ] {
            let tx_bt = tx.clone();
            subs.push(conn.signal_subscribe(
                Some(BLUEZ_BUS),
                Some(PROPS_IFACE),
                Some("PropertiesChanged"),
                None,
                Some(bt_iface),
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, _, params| {
                    if let Some(changed) = props_changed_dict(params, bt_iface)
                        && changed.contains_key(bt_prop)
                    {
                        let _ = tx_bt.send(WatcherEvent::RefreshRadios);
                    }
                },
            ));
        }

        // --- UPower (#3 Charging/Full, #4 Low/Critical Battery & Bluetooth peripheral battery) ---
        let tx_up = tx.clone();
        subs.push(conn.signal_subscribe(
            Some(UPOWER_BUS),
            Some(PROPS_IFACE),
            Some("PropertiesChanged"),
            None,
            Some("org.freedesktop.UPower.Device"),
            gio::DBusSignalFlags::NONE,
            move |_, _, obj_path, _, _, params| {
                if let Some(changed) = props_changed_dict(params, "org.freedesktop.UPower.Device")
                {
                    if changed.contains_key("State")
                        || changed.contains_key("Percentage")
                        || changed.contains_key("IsPresent")
                        || changed.contains_key("TimeToFull")
                        || changed.contains_key("TimeToEmpty")
                    {
                        if is_upower_peripheral_path(obj_path) {
                            let _ = tx_up.send(WatcherEvent::RefreshRadios);
                        } else {
                            let _ = tx_up.send(WatcherEvent::RefreshBattery);
                        }
                    }
                }
            },
        ));
        for up_sig in ["DeviceAdded", "DeviceRemoved"] {
            let tx_up_dev = tx.clone();
            subs.push(conn.signal_subscribe(
                Some(UPOWER_BUS),
                Some(UPOWER_BUS),
                Some(up_sig),
                Some("/org/freedesktop/UPower"),
                None,
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, _, params| {
                    let first = (params.n_children() > 0).then(|| params.child_value(0));
                    if first
                        .as_ref()
                        .and_then(|v| v.str())
                        .is_some_and(is_upower_peripheral_path)
                    {
                        let _ = tx_up_dev.send(WatcherEvent::RefreshRadios);
                    }
                },
            ));
        }

        // --- Power Profiles (#14 Performance / Balanced / Power Saver) ---
        let last_profile = Rc::new(Cell::new(None::<PowerProfile>));
        {
            let conn_seed = conn.clone();
            let last_seed = Rc::clone(&last_profile);
            glib::MainContext::default().spawn_local(async move {
                let initial = query_power_profile(&conn_seed, PP_NEW_BUS, PP_NEW_PATH)
                    .await
                    .or(query_power_profile(&conn_seed, PP_OLD_BUS, PP_OLD_PATH).await);
                if last_seed.get().is_none() {
                    last_seed.set(initial);
                }
            });
        }
        for (bus, path) in [(PP_NEW_BUS, PP_NEW_PATH), (PP_OLD_BUS, PP_OLD_PATH)] {
            let tx_pp = tx.clone();
            let last_pp = Rc::clone(&last_profile);
            subs.push(conn.signal_subscribe(
                Some(bus),
                Some(PROPS_IFACE),
                Some("PropertiesChanged"),
                Some(path),
                Some(bus),
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, _, params| {
                    let Some(changed) = props_changed_dict(params, bus) else {
                        return;
                    };
                    let Some(raw) = changed.get("ActiveProfile").and_then(variant_str) else {
                        return;
                    };
                    let Some(profile) = PowerProfile::parse(&raw) else {
                        return;
                    };
                    if last_pp.replace(Some(profile)) != Some(profile) {
                        let _ = tx_pp.send(WatcherEvent::PowerProfile(profile));
                    }
                },
            ));
        }

        // --- UDisks2 (#12a Removable USB Storage Mount / Eject) ---
        let usb_cache: Rc<RefCell<HashMap<String, UsbFsState>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let usb_ready = Rc::new(Cell::new(false));
        {
            let conn_seed = conn.clone();
            let cache_seed = Rc::clone(&usb_cache);
            let ready_seed = Rc::clone(&usb_ready);
            glib::MainContext::default().spawn_local(async move {
                if let Some(entries) = fetch_udisks_removable_fs(&conn_seed).await {
                    *cache_seed.borrow_mut() = entries;
                }
                ready_seed.set(true);
            });
        }

        // Watch Filesystem.MountPoints changes
        {
            let conn_fs = conn.clone();
            let cache_fs = Rc::clone(&usb_cache);
            let ready_fs = Rc::clone(&usb_ready);
            let tx_fs = tx.clone();
            subs.push(conn.signal_subscribe(
                Some(UDISKS_BUS),
                Some(PROPS_IFACE),
                Some("PropertiesChanged"),
                None,
                Some("org.freedesktop.UDisks2.Filesystem"),
                gio::DBusSignalFlags::NONE,
                move |_, _, obj_path, _, _, params| {
                    if !ready_fs.get() || !obj_path.starts_with("/org/freedesktop/UDisks2/block_devices/") {
                        return;
                    }
                    let Some(changed) =
                        props_changed_dict(params, "org.freedesktop.UDisks2.Filesystem")
                    else {
                        return;
                    };
                    let Some(mounts_v) = changed.get("MountPoints") else {
                        return;
                    };
                    let mounts = parse_udisks_mount_points(mounts_v);
                    let now_mounted = !mounts.is_empty();
                    let first_mount = mounts.into_iter().next();
                    let path_owned = obj_path.to_owned();

                    // Fast path if already cached.
                    {
                        let mut cache = cache_fs.borrow_mut();
                        if let Some(entry) = cache.get_mut(&path_owned) {
                            if entry.mounted == now_mounted {
                                return;
                            }
                            entry.mounted = now_mounted;
                            if entry.label.is_empty() {
                                if let Some(ref mp) = first_mount {
                                    entry.label = mountpoint_basename(mp);
                                }
                            }
                            let label = if entry.label.is_empty() {
                                String::from("USB Drive")
                            } else {
                                entry.label.clone()
                            };
                            let _ = tx_fs.send(WatcherEvent::UsbStorage {
                                mounted: now_mounted,
                                label,
                                size_hint: entry.size_hint.clone(),
                            });
                            return;
                        }
                    }

                    // Newly plugged device not yet in cache: inspect asynchronously.
                    if now_mounted {
                        let conn_q = conn_fs.clone();
                        let cache_q = Rc::clone(&cache_fs);
                        let tx_q = tx_fs.clone();
                        glib::MainContext::default().spawn_local(async move {
                            let Some(mut entry) = inspect_udisks_block(&conn_q, &path_owned).await
                            else {
                                return;
                            };
                            entry.mounted = true;
                            if entry.label.is_empty() {
                                if let Some(ref mp) = first_mount {
                                    entry.label = mountpoint_basename(mp);
                                }
                            }
                            if entry.label.is_empty() {
                                entry.label = String::from("USB Drive");
                            }
                            let label = entry.label.clone();
                            let size_hint = entry.size_hint.clone();
                            cache_q.borrow_mut().insert(path_owned, entry);
                            let _ = tx_q.send(WatcherEvent::UsbStorage {
                                mounted: true,
                                label,
                                size_hint,
                            });
                        });
                    }
                },
            ));
        }

        // Watch InterfacesRemoved (in case a mounted USB drive is removed/powered off directly)
        {
            let cache_rm = Rc::clone(&usb_cache);
            let ready_rm = Rc::clone(&usb_ready);
            let tx_rm = tx.clone();
            subs.push(conn.signal_subscribe(
                Some(UDISKS_BUS),
                Some(OBJ_MGR_IFACE),
                Some("InterfacesRemoved"),
                Some(UDISKS_ROOT),
                None,
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, _, params| {
                    if !ready_rm.get() || params.n_children() < 1 {
                        return;
                    }
                    let Some(obj_path) = params.child_value(0).str().map(str::to_owned) else {
                        return;
                    };
                    if let Some(entry) = cache_rm.borrow_mut().remove(&obj_path) {
                        if entry.mounted {
                            let label = if entry.label.is_empty() {
                                String::from("USB Drive")
                            } else {
                                entry.label
                            };
                            let _ = tx_rm.send(WatcherEvent::UsbStorage {
                                mounted: false,
                                label,
                                size_hint: entry.size_hint,
                            });
                        }
                    }
                },
            ));
        }

        Self { conn, subs }
    }
}

async fn query_power_profile(
    conn: &DBusConnection,
    bus: &str,
    path: &str,
) -> Option<PowerProfile> {
    let reply = conn
        .call_future(
            Some(bus),
            path,
            PROPS_IFACE,
            "Get",
            Some(&(bus, "ActiveProfile").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
        )
        .await
        .ok()?;
    if reply.n_children() < 1 {
        return None;
    }
    let raw = variant_str(&reply.child_value(0))?;
    PowerProfile::parse(&raw)
}

async fn fetch_udisks_removable_fs(conn: &DBusConnection) -> Option<HashMap<String, UsbFsState>> {
    let reply = conn
        .call_future(
            Some(UDISKS_BUS),
            UDISKS_ROOT,
            OBJ_MGR_IFACE,
            "GetManagedObjects",
            None,
            None,
            gio::DBusCallFlags::NONE,
            1_500,
        )
        .await
        .ok()?;
    if reply.n_children() < 1 {
        return None;
    }
    let objects = reply.child_value(0);
    // First pass: collect Drive metadata (path -> (is_removable_or_usb, model))
    let mut drives: HashMap<String, (bool, String)> = HashMap::new();
    let mut blocks: Vec<(String, HashMap<String, Variant>, Vec<String>)> = Vec::new();

    for i in 0..objects.n_children() {
        let entry = objects.child_value(i);
        if entry.n_children() != 2 {
            continue;
        }
        let Some(path) = entry.child_value(0).str().map(str::to_owned) else {
            continue;
        };
        let ifaces = entry.child_value(1);
        let mut drive_props = None;
        let mut block_props = None;
        let mut fs_mounts = None;

        for j in 0..ifaces.n_children() {
            let iface_entry = ifaces.child_value(j);
            if iface_entry.n_children() != 2 {
                continue;
            }
            let iface_val = iface_entry.child_value(0);
            let Some(iface_name) = iface_val.str() else {
                continue;
            };
            match iface_name {
                "org.freedesktop.UDisks2.Drive" => {
                    drive_props = parse_vardict(&iface_entry.child_value(1));
                }
                "org.freedesktop.UDisks2.Block" => {
                    block_props = parse_vardict(&iface_entry.child_value(1));
                }
                "org.freedesktop.UDisks2.Filesystem" => {
                    if let Some(d) = parse_vardict(&iface_entry.child_value(1)) {
                        fs_mounts = d.get("MountPoints").map(parse_udisks_mount_points);
                    }
                }
                _ => {}
            }
        }

        if let Some(d) = drive_props {
            let removable = d.get("Removable").and_then(variant_bool).unwrap_or(false)
                || d.get("MediaRemovable")
                    .and_then(variant_bool)
                    .unwrap_or(false);
            let bus = d.get("ConnectionBus").and_then(variant_str).unwrap_or_default();
            let model = format_drive_name(
                d.get("Vendor").and_then(variant_str).as_deref().unwrap_or(""),
                d.get("Model").and_then(variant_str).as_deref().unwrap_or(""),
            );
            drives.insert(path.clone(), (removable || bus == "usb", model));
        }
        if let (Some(b), Some(mounts)) = (block_props, fs_mounts) {
            blocks.push((path, b, mounts));
        }
    }

    let mut out = HashMap::new();
    for (path, b, mounts) in blocks {
        if b.get("HintIgnore").and_then(variant_bool).unwrap_or(false)
            || b.get("HintSystem").and_then(variant_bool).unwrap_or(false)
        {
            continue;
        }
        let drive_path = b.get("Drive").and_then(variant_str).unwrap_or_default();
        let Some((is_usb_rem, drive_model)) = drives.get(&drive_path) else {
            continue;
        };
        if !*is_usb_rem {
            continue;
        }
        let id_label = b.get("IdLabel").and_then(variant_str).unwrap_or_default();
        let size_hint = b
            .get("Size")
            .and_then(variant_u64)
            .filter(|&sz| sz > 0)
            .map(format_bytes_human);
        let label = pick_usb_label(&id_label, drive_model, mounts.first().map(String::as_str));
        out.insert(
            path,
            UsbFsState {
                label,
                size_hint,
                mounted: !mounts.is_empty(),
            },
        );
    }
    Some(out)
}

async fn inspect_udisks_block(conn: &DBusConnection, block_path: &str) -> Option<UsbFsState> {
    let reply = conn
        .call_future(
            Some(UDISKS_BUS),
            block_path,
            PROPS_IFACE,
            "GetAll",
            Some(&("org.freedesktop.UDisks2.Block",).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            600,
        )
        .await
        .ok()?;
    if reply.n_children() < 1 {
        return None;
    }
    let b = parse_vardict(&reply.child_value(0))?;
    if b.get("HintIgnore").and_then(variant_bool).unwrap_or(false)
        || b.get("HintSystem").and_then(variant_bool).unwrap_or(false)
    {
        return None;
    }
    let drive_path = b.get("Drive").and_then(variant_str)?;
    if drive_path.is_empty() || drive_path == "/" {
        return None;
    }
    let drive_reply = conn
        .call_future(
            Some(UDISKS_BUS),
            &drive_path,
            PROPS_IFACE,
            "GetAll",
            Some(&("org.freedesktop.UDisks2.Drive",).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            600,
        )
        .await
        .ok()?;
    if drive_reply.n_children() < 1 {
        return None;
    }
    let d = parse_vardict(&drive_reply.child_value(0))?;
    let removable = d.get("Removable").and_then(variant_bool).unwrap_or(false)
        || d.get("MediaRemovable")
            .and_then(variant_bool)
            .unwrap_or(false);
    let bus = d.get("ConnectionBus").and_then(variant_str).unwrap_or_default();
    if !removable && bus != "usb" {
        return None;
    }
    let drive_model = format_drive_name(
        d.get("Vendor").and_then(variant_str).as_deref().unwrap_or(""),
        d.get("Model").and_then(variant_str).as_deref().unwrap_or(""),
    );
    let id_label = b.get("IdLabel").and_then(variant_str).unwrap_or_default();
    let size_hint = b
        .get("Size")
        .and_then(variant_u64)
        .filter(|&sz| sz > 0)
        .map(format_bytes_human);
    Some(UsbFsState {
        label: pick_usb_label(&id_label, &drive_model, None),
        size_hint,
        mounted: false,
    })
}

fn format_drive_name(vendor: &str, model: &str) -> String {
    let v = vendor.trim();
    let m = model.trim();
    if m.is_empty() {
        return v.to_owned();
    }
    if v.is_empty() || m.to_ascii_lowercase().contains(&v.to_ascii_lowercase()) {
        m.to_owned()
    } else {
        format!("{v} {m}")
    }
}

fn pick_usb_label(id_label: &str, drive_model: &str, mount_point: Option<&str>) -> String {
    let lbl = id_label.trim();
    if !lbl.is_empty() {
        return lbl.to_owned();
    }
    let mdl = drive_model.trim();
    if !mdl.is_empty() {
        return mdl.to_owned();
    }
    if let Some(mp) = mount_point {
        let base = mountpoint_basename(mp);
        if !base.is_empty() {
            return base;
        }
    }
    String::new()
}

fn mountpoint_basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn format_bytes_human(bytes: u64) -> String {
    const TB: f64 = 1_000_000_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= TB {
        let v = b / TB;
        if (v - v.round()).abs() < 0.05 {
            format!("{:.0} TB", v)
        } else {
            format!("{v:.1} TB")
        }
    } else if b >= GB {
        let v = b / GB;
        if v >= 10.0 || (v - v.round()).abs() < 0.05 {
            format!("{:.0} GB", v)
        } else {
            format!("{v:.1} GB")
        }
    } else {
        format!("{:.0} MB", (b / MB).max(1.0))
    }
}

fn parse_udisks_mount_points(v: &Variant) -> Vec<String> {
    let v = unbox_variant(v.clone());
    let mut out = Vec::new();
    for i in 0..v.n_children() {
        let item = v.child_value(i);
        let mut bytes = Vec::with_capacity(item.n_children());
        for b_idx in 0..item.n_children() {
            if let Some(byte) = item.child_value(b_idx).get::<u8>() {
                if byte == 0 {
                    break;
                }
                bytes.push(byte);
            }
        }
        if !bytes.is_empty() {
            if let Ok(s) = String::from_utf8(bytes) {
                out.push(s);
            }
        }
    }
    out
}

fn unbox_variant(mut v: Variant) -> Variant {
    while v.type_().as_str() == "v" && v.n_children() == 1 {
        v = v.child_value(0);
    }
    v
}

fn props_changed_dict(params: &Variant, expected_iface: &str) -> Option<HashMap<String, Variant>> {
    if params.n_children() < 2 {
        return None;
    }
    let iface_val = params.child_value(0);
    let iface = iface_val.str()?;
    if iface != expected_iface {
        return None;
    }
    parse_vardict(&params.child_value(1))
}

fn parse_vardict(dict: &Variant) -> Option<HashMap<String, Variant>> {
    let dict = unbox_variant(dict.clone());
    if dict.type_().as_str() != "a{sv}" {
        return None;
    }
    let n = dict.n_children();
    let mut out = HashMap::with_capacity(n);
    for i in 0..n {
        let entry = dict.child_value(i);
        if entry.n_children() == 2 {
            if let Some(key) = entry.child_value(0).str() {
                let val = unbox_variant(entry.child_value(1));
                out.insert(key.to_owned(), val);
            }
        }
    }
    Some(out)
}

fn variant_str(v: &Variant) -> Option<String> {
    let v = unbox_variant(v.clone());
    v.str().map(str::to_owned)
}

fn variant_bool(v: &Variant) -> Option<bool> {
    unbox_variant(v.clone()).get::<bool>()
}

fn variant_u64(v: &Variant) -> Option<u64> {
    let v = unbox_variant(v.clone());
    v.get::<u64>()
        .or_else(|| v.get::<i64>().and_then(|n| u64::try_from(n).ok()))
}

// =========================================================================
// 2. Audio Watcher (#5 Volume & Mute OSD + #6 Audio Output Switch — NO mic!)
// =========================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
struct SinkSnapshot {
    name: String,
    active_port: String,
    label: String,
    is_headphones: bool,
    volume_pct: u16,
    muted: bool,
}

#[derive(Deserialize)]
struct PactlSinkJson {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    active_port: Option<String>,
    #[serde(default)]
    ports: Vec<PactlPortJson>,
    #[serde(default)]
    volume: HashMap<String, PactlChannelVol>,
    #[serde(default)]
    properties: HashMap<String, String>,
}

#[derive(Deserialize)]
struct PactlPortJson {
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct PactlChannelVol {
    #[serde(default)]
    value_percent: String,
}

fn spawn_audio_watcher(
    tx: mpsc::UnboundedSender<WatcherEvent>,
    stop: Arc<AtomicBool>,
    child_pids: Arc<Mutex<Vec<u32>>>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("reisland-audio".into())
        .spawn(move || {
            let mut baseline = read_default_sink();
            let mut last_query = Instant::now() - Duration::from_secs(1);

            while !stop.load(Ordering::Relaxed) {
                let Ok(mut child) = Command::new("pactl")
                    .arg("subscribe")
                    .env("LC_ALL", "C")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                else {
                    // `pactl` unavailable; nothing to watch.
                    return;
                };
                register_child_pid(&child_pids, child.id());
                let Some(stdout) = child.stdout.take() else {
                    terminate_child(&mut child, &child_pids);
                    return;
                };
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();

                // Re-seed if baseline was unavailable before pipewire-pulse finished booting.
                if baseline.is_none() {
                    baseline = read_default_sink();
                }

                while !stop.load(Ordering::Relaxed) {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            // Explicitly watch ONLY sink & server events — ignore source/mic events!
                            let interesting = (trimmed.contains(" on sink #")
                                && !trimmed.contains("sink-input"))
                                || trimmed.contains(" on server #");
                            if !interesting {
                                continue;
                            }
                            let now = Instant::now();
                            if now.saturating_duration_since(last_query) < Duration::from_millis(25)
                            {
                                continue;
                            }
                            last_query = now;

                            let Some(next) = read_default_sink() else {
                                continue;
                            };
                            let Some(prev) = baseline.as_ref() else {
                                baseline = Some(next);
                                continue;
                            };

                            if next.name != prev.name || next.active_port != prev.active_port {
                                let _ = tx.send(WatcherEvent::AudioOutput {
                                    label: next.label.clone(),
                                    is_headphones: next.is_headphones,
                                });
                            } else if next.muted != prev.muted || next.volume_pct != prev.volume_pct
                            {
                                let _ = tx.send(WatcherEvent::Volume {
                                    percent: next.volume_pct,
                                    muted: next.muted,
                                    sink_label: next.label.clone(),
                                });
                            }
                            baseline = Some(next);
                        }
                    }
                }

                terminate_child(&mut child, &child_pids);
                if !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(2));
                }
            }
        })
        .ok()
}

fn run_cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn read_default_sink() -> Option<SinkSnapshot> {
    let default_name = run_cmd_stdout("pactl", &["get-default-sink"])?
        .trim()
        .to_owned();
    if default_name.is_empty() {
        return None;
    }
    if let Some(json_raw) = run_cmd_stdout("pactl", &["-f", "json", "list", "sinks"]) {
        if let Some(snap) = parse_pactl_sinks_json(&json_raw, &default_name) {
            return Some(snap);
        }
    }
    // Plain-text fallback if JSON format isn't supported.
    let vol_raw = run_cmd_stdout("pactl", &["get-sink-volume", "@DEFAULT_SINK@"])?;
    let mute_raw = run_cmd_stdout("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])?;
    let volume_pct = parse_pactl_plain_volume(&vol_raw)?;
    let muted = mute_raw.to_ascii_lowercase().contains("yes");
    let is_headphones = default_name.starts_with("bluez_");
    Some(SinkSnapshot {
        label: if is_headphones {
            String::from("Bluetooth Audio")
        } else {
            String::from("Speakers")
        },
        name: default_name,
        active_port: String::new(),
        is_headphones,
        volume_pct,
        muted,
    })
}

fn parse_pactl_sinks_json(raw: &str, default_name: &str) -> Option<SinkSnapshot> {
    let sinks: Vec<PactlSinkJson> = serde_json::from_str(raw).ok()?;
    let sink = sinks.into_iter().find(|s| s.name == default_name)?;

    let mut pct_sum: u32 = 0;
    let mut pct_count: u32 = 0;
    for ch in sink.volume.values() {
        if let Some(num) = ch
            .value_percent
            .trim()
            .strip_suffix('%')
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            pct_sum += num;
            pct_count += 1;
        }
    }
    let volume_pct = (pct_sum + pct_count / 2)
        .checked_div(pct_count)
        .unwrap_or(0)
        .min(200) as u16;

    let active_port = sink.active_port.clone().unwrap_or_default();
    let active_port_desc = sink
        .ports
        .iter()
        .find(|p| p.name == active_port)
        .map(|p| p.description.trim().to_owned())
        .filter(|s| !s.is_empty());

    let form_factor = sink
        .properties
        .get("device.form_factor")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let icon_name = sink
        .properties
        .get("device.icon_name")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let port_lower = active_port.to_ascii_lowercase();
    let desc_lower = sink.description.to_ascii_lowercase();
    let is_bt = sink.name.starts_with("bluez_")
        || sink
            .properties
            .get("device.bus")
            .is_some_and(|b| b.eq_ignore_ascii_case("bluetooth"));

    let is_headphones = port_lower.contains("headphone")
        || port_lower.contains("headset")
        || form_factor.contains("headphone")
        || form_factor.contains("headset")
        || form_factor.contains("hands-free")
        || icon_name.contains("headphone")
        || icon_name.contains("headset")
        || (is_bt && !form_factor.contains("speaker") && !desc_lower.contains("speaker"));

    let label = clean_sink_label(&sink, active_port_desc.as_deref(), is_bt);

    Some(SinkSnapshot {
        name: sink.name,
        active_port,
        label,
        is_headphones,
        volume_pct,
        muted: sink.mute,
    })
}

fn clean_sink_label(
    sink: &PactlSinkJson,
    active_port_desc: Option<&str>,
    is_bt: bool,
) -> String {
    if is_bt {
        let desc = sink.description.trim();
        if !desc.is_empty() {
            return desc.to_owned();
        }
    }
    if let Some(port_desc) = active_port_desc {
        let lower = port_desc.to_ascii_lowercase();
        if lower == "speaker" || lower == "speakers" || lower == "analog output" {
            return String::from("Speakers");
        }
        if lower == "headphones" || lower.starts_with("headphones") {
            return String::from("Headphones");
        }
        if lower.contains("hdmi") || lower.contains("displayport") {
            return String::from("HDMI / DisplayPort");
        }
        if !port_desc.is_empty() && port_desc.len() <= 28 {
            return port_desc.to_owned();
        }
    }
    let raw = sink
        .properties
        .get("device.nick")
        .or_else(|| sink.properties.get("node.nick"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&sink.description);
    let trimmed = raw
        .trim()
        .trim_end_matches(" Analog Stereo")
        .trim_end_matches(" Digital Stereo (HDMI)")
        .trim_end_matches(" Pro")
        .trim();
    if trimmed.is_empty() {
        String::from("Audio Output")
    } else {
        trimmed.to_owned()
    }
}

fn parse_pactl_plain_volume(raw: &str) -> Option<u16> {
    let mut sum = 0u32;
    let mut count = 0u32;
    for tok in raw.split_whitespace() {
        if let Some(num) = tok.strip_suffix('%').and_then(|s| s.parse::<u32>().ok()) {
            sum += num;
            count += 1;
        }
    }
    (count > 0).then(|| ((sum + count / 2) / count).min(200) as u16)
}

// =========================================================================
// 3. Backlight, Keyboard LED & Power Supply Hardware Watcher (#7 + fast #3/#4)
// =========================================================================

struct BacklightDevice {
    dir: PathBuf,
    max: u32,
}

fn discover_screen_backlight() -> Option<BacklightDevice> {
    let entries = fs::read_dir("/sys/class/backlight").ok()?;
    let mut best: Option<(u8, BacklightDevice)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(max) = read_sysfs_u32(&dir.join("max_brightness")).filter(|&m| m > 0) else {
            continue;
        };
        let kind = fs::read_to_string(dir.join("type")).unwrap_or_default();
        let rank = match kind.trim() {
            "raw" => 0,
            "platform" => 1,
            _ => 2,
        };
        if best.as_ref().is_none_or(|(r, _)| rank < *r) {
            best = Some((rank, BacklightDevice { dir, max }));
        }
    }
    best.map(|(_, dev)| dev)
}

fn discover_kbd_backlight() -> Option<BacklightDevice> {
    let entries = fs::read_dir("/sys/class/leds").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.to_ascii_lowercase().contains("kbd_backlight") {
            continue;
        }
        if let Some(max) = read_sysfs_u32(&dir.join("max_brightness")).filter(|&m| m > 0) {
            return Some(BacklightDevice { dir, max });
        }
    }
    None
}

fn read_sysfs_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn read_screen_percent(dev: &BacklightDevice) -> Option<u8> {
    let cur = read_sysfs_u32(&dev.dir.join("actual_brightness"))
        .or_else(|| read_sysfs_u32(&dev.dir.join("brightness")))?;
    let pct = ((u64::from(cur) * 100 + u64::from(dev.max) / 2) / u64::from(dev.max)).min(100);
    Some(pct as u8)
}

fn read_kbd_level(dev: &BacklightDevice) -> Option<u32> {
    read_sysfs_u32(&dev.dir.join("brightness")).map(|v| v.min(dev.max))
}

fn spawn_backlight_watcher(
    tx: mpsc::UnboundedSender<WatcherEvent>,
    stop: Arc<AtomicBool>,
    child_pids: Arc<Mutex<Vec<u32>>>,
    wake_fd: Option<Arc<std::os::fd::OwnedFd>>,
) -> Option<JoinHandle<()>> {
    let screen = discover_screen_backlight();
    let kbd = discover_kbd_backlight();
    let platform_profile_path = PathBuf::from("/sys/firmware/acpi/platform_profile");
    let has_platform_profile = platform_profile_path.exists();

    thread::Builder::new()
        .name("reisland-hw".into())
        .spawn(move || {
            let mut last_screen = screen.as_ref().and_then(read_screen_percent);
            let mut last_kbd = kbd.as_ref().and_then(read_kbd_level);
            let mut last_platform = if has_platform_profile {
                fs::read_to_string(&platform_profile_path)
                    .ok()
                    .and_then(|s| PowerProfile::parse(&s))
            } else {
                None
            };

            // 1. Optional inotify on backlight/kbd brightness sysfs files.
            // SAFETY: `inotify_init1` is called with valid flags and its return value is checked (`>= 0`).
            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd >= 0 {
                let watch_file = |p: &Path| {
                    if let Ok(cstr) = CString::new(p.as_os_str().as_encoded_bytes()) {
                        // SAFETY: `inotify_fd` is valid and `cstr.as_ptr()` is a NUL-terminated path.
                        unsafe {
                            libc::inotify_add_watch(
                                inotify_fd,
                                cstr.as_ptr(),
                                libc::IN_MODIFY | libc::IN_CLOSE_WRITE,
                            );
                        }
                    }
                };
                if let Some(ref s) = screen {
                    watch_file(&s.dir.join("brightness"));
                }
                if let Some(ref k) = kbd {
                    watch_file(&k.dir.join("brightness"));
                }
                if has_platform_profile {
                    watch_file(&platform_profile_path);
                }
            }

            // 2. Optional POLLPRI handle on `brightness_hw_changed` (ASUS/ThinkPad Fn keys!).
            let hw_changed_file: Option<File> = kbd
                .as_ref()
                .and_then(|k| File::open(k.dir.join("brightness_hw_changed")).ok());
            if let Some(ref f) = hw_changed_file {
                drain_sysfs_pri(f);
            }

            // 3. Optional `udevadm monitor --udev -s backlight -s leds -s power_supply` pipe.
            let mut udev_child = Command::new("udevadm")
                .args([
                    "monitor",
                    "--udev",
                    "-s",
                    "backlight",
                    "-s",
                    "leds",
                    "-s",
                    "power_supply",
                ])
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            let mut udev_stdout = udev_child.as_mut().and_then(|c| {
                register_child_pid(&child_pids, c.id());
                c.stdout.take()
            });
            if let Some(ref stdout) = udev_stdout {
                set_nonblocking(stdout.as_raw_fd());
            }

            let mut udev_buf = [0u8; 4096];
            let mut inotify_buf = [0u8; 1024];

            while !stop.load(Ordering::Relaxed) {
                let mut fds: Vec<libc::pollfd> = Vec::with_capacity(4);
                let idx_wake = wake_fd.as_ref().map(|wfd| {
                    fds.push(libc::pollfd {
                        fd: wfd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    fds.len() - 1
                });
                let idx_inotify = if inotify_fd >= 0 {
                    fds.push(libc::pollfd {
                        fd: inotify_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    Some(fds.len() - 1)
                } else {
                    None
                };
                let idx_pri = if let Some(ref f) = hw_changed_file {
                    fds.push(libc::pollfd {
                        fd: f.as_raw_fd(),
                        events: libc::POLLPRI | libc::POLLERR,
                        revents: 0,
                    });
                    Some(fds.len() - 1)
                } else {
                    None
                };
                let idx_udev = if let Some(ref stdout) = udev_stdout {
                    fds.push(libc::pollfd {
                        fd: stdout.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    Some(fds.len() - 1)
                } else {
                    None
                };

                if fds.len() <= usize::from(idx_wake.is_some()) {
                    break;
                }

                let timeout_ms = if idx_wake.is_some() { -1 } else { 500 };
                // SAFETY: `fds` is a valid non-empty slice of initialized `pollfd` structs over live fds.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
                if rc <= 0 {
                    continue;
                }
                if let Some(i) = idx_wake
                    && (fds[i].revents & libc::POLLIN) != 0
                {
                    break;
                }

                let mut check_screen = false;
                let mut check_kbd = false;
                let mut check_power = false;
                let mut check_peripheral_power = false;
                let mut check_platform = false;

                if let Some(i) = idx_inotify {
                    if (fds[i].revents & libc::POLLIN) != 0 {
                        loop {
                            // SAFETY: `inotify_fd` is valid non-blocking fd and `inotify_buf` is valid writable memory.
                            let n = unsafe {
                                libc::read(
                                    inotify_fd,
                                    inotify_buf.as_mut_ptr().cast(),
                                    inotify_buf.len(),
                                )
                            };
                            if n <= 0 {
                                break;
                            }
                        }
                        check_screen = true;
                        check_kbd = true;
                        check_platform = has_platform_profile;
                    }
                }

                if let Some(i) = idx_pri {
                    if (fds[i].revents & (libc::POLLPRI | libc::POLLERR)) != 0 {
                        if let Some(ref f) = hw_changed_file {
                            drain_sysfs_pri(f);
                        }
                        check_kbd = true;
                    }
                }

                if let Some(i) = idx_udev {
                    let mut udev_eof = (fds[i].revents
                        & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                        != 0;
                    if (fds[i].revents & libc::POLLIN) != 0 {
                        if let Some(ref stdout) = udev_stdout {
                            loop {
                                // SAFETY: `stdout` fd is valid non-blocking fd and `udev_buf` is valid writable memory.
                                let n = unsafe {
                                    libc::read(
                                        stdout.as_raw_fd(),
                                        udev_buf.as_mut_ptr().cast(),
                                        udev_buf.len(),
                                    )
                                };
                                if n == 0 {
                                    udev_eof = true;
                                    break;
                                }
                                if n < 0 {
                                    if std::io::Error::last_os_error().kind()
                                        != std::io::ErrorKind::WouldBlock
                                    {
                                        udev_eof = true;
                                    }
                                    break;
                                }
                                let chunk = String::from_utf8_lossy(&udev_buf[..n as usize]);
                                if chunk.contains("(backlight)") {
                                    check_screen = true;
                                }
                                if chunk.contains("(leds)") {
                                    check_kbd = true;
                                }
                                if chunk.contains("(power_supply)") {
                                    check_power = true;
                                    if is_udev_peripheral_power_supply(&chunk) {
                                        check_peripheral_power = true;
                                    }
                                }
                            }
                        }
                    }
                    if udev_eof {
                        udev_stdout = None;
                        if let Some(mut child) = udev_child.take() {
                            terminate_child(&mut child, &child_pids);
                        }
                    }
                }

                if check_screen {
                    if let Some(ref dev) = screen {
                        if let Some(pct) = read_screen_percent(dev) {
                            if last_screen != Some(pct) {
                                last_screen = Some(pct);
                                let _ = tx.send(WatcherEvent::ScreenBrightness { percent: pct });
                            }
                        }
                    }
                }
                if check_kbd {
                    if let Some(ref dev) = kbd {
                        if let Some(cur) = read_kbd_level(dev) {
                            if last_kbd != Some(cur) {
                                last_kbd = Some(cur);
                                let _ = tx.send(WatcherEvent::KeyboardBrightness {
                                    current: cur,
                                    max: dev.max,
                                });
                            }
                        }
                    }
                }
                if check_power {
                    let _ = tx.send(WatcherEvent::RefreshBattery);
                }
                if check_peripheral_power {
                    let _ = tx.send(WatcherEvent::RefreshRadios);
                }
                if check_platform {
                    if let Some(prof) = fs::read_to_string(&platform_profile_path)
                        .ok()
                        .and_then(|s| PowerProfile::parse(&s))
                    {
                        if last_platform != Some(prof) {
                            last_platform = Some(prof);
                            let _ = tx.send(WatcherEvent::PowerProfile(prof));
                        }
                    }
                }
            }

            if inotify_fd >= 0 {
                // SAFETY: `inotify_fd` was opened in this thread and is closed once on exit.
                unsafe {
                    libc::close(inotify_fd);
                }
            }
            if let Some(mut child) = udev_child {
                terminate_child(&mut child, &child_pids);
            }
        })
        .ok()
}

fn drain_sysfs_pri(file: &File) {
    let fd = file.as_raw_fd();
    let mut buf = [0u8; 32];
    // SAFETY: `fd` is borrowed from open `file`, and `buf` is valid stack storage.
    unsafe {
        libc::lseek(fd, 0, libc::SEEK_SET);
        let _ = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
    }
}

fn set_nonblocking(fd: libc::c_int) {
    // SAFETY: `fd` is a valid open pipe fd; `fcntl` F_GETFL/F_SETFL has no pointer args.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

// =========================================================================
// 4. Wayland Clipboard Watcher (#18 via `wl-paste --watch`)
// =========================================================================

fn spawn_clipboard_watcher(
    tx: mpsc::UnboundedSender<WatcherEvent>,
    stop: Arc<AtomicBool>,
    child_pids: Arc<Mutex<Vec<u32>>>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("reisland-clip".into())
        .spawn(move || {
            let mut last_sent: Option<(ClipboardPreview, Instant)> = None;

            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                let mut saw_first = false;
                let Ok(mut child) = Command::new("wl-paste")
                    .args([
                        "--watch",
                        "/bin/sh",
                        "-c",
                        r#"printf '%s\n' "${CLIPBOARD_STATE:-data}""#,
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                else {
                    // `wl-paste` not installed.
                    return;
                };
                register_child_pid(&child_pids, child.id());
                let Some(stdout) = child.stdout.take() else {
                    terminate_child(&mut child, &child_pids);
                    return;
                };

                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                while !stop.load(Ordering::Relaxed) {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let state = line.trim();
                            // Suppress the immediate initial callback for pre-existing clipboard contents.
                            if !saw_first {
                                saw_first = true;
                                if started.elapsed() < Duration::from_millis(800) {
                                    continue;
                                }
                            }
                            if state.is_empty() || state == "nil" || state == "clear" {
                                continue;
                            }
                            let preview = if state == "sensitive" {
                                Some(ClipboardPreview::Secret)
                            } else {
                                inspect_clipboard_preview()
                            };
                            let Some(preview) = preview else {
                                continue;
                            };
                            let now = Instant::now();
                            let dup = last_sent.as_ref().is_some_and(|(prev, ts)| {
                                prev == &preview
                                    && now.saturating_duration_since(*ts)
                                        < Duration::from_millis(450)
                            });
                            if dup {
                                continue;
                            }
                            last_sent = Some((preview.clone(), now));
                            if tx.send(WatcherEvent::Clipboard(preview)).is_err() {
                                terminate_child(&mut child, &child_pids);
                                return;
                            }
                        }
                    }
                }

                terminate_child(&mut child, &child_pids);
                if !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(2));
                }
            }
        })
        .ok()
}

fn inspect_clipboard_preview() -> Option<ClipboardPreview> {
    let types_raw = run_cmd_stdout("wl-paste", &["--list-types"])?;
    let types: Vec<&str> = types_raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if types.is_empty() {
        return None;
    }

    if is_sensitive_mime_list(&types) {
        return Some(ClipboardPreview::Secret);
    }

    // Files copied in a file manager
    if types.contains(&"text/uri-list") {
        if let Some(bytes) = read_wl_paste_prefix("text/uri-list", 4096) {
            if let Some(summary) = summarize_uri_list(&String::from_utf8_lossy(&bytes)) {
                return Some(ClipboardPreview::Files(summary));
            }
        }
    }

    // Plain text preview
    if let Some(text_mime) = types
        .iter()
        .find(|&&t| t == "text/plain;charset=utf-8")
        .or_else(|| types.iter().find(|&&t| t == "text/plain"))
        .or_else(|| types.iter().find(|&&t| t == "UTF8_STRING"))
        .copied()
    {
        if let Some(bytes) = read_wl_paste_prefix(text_mime, 256) {
            let text = clean_clipboard_text_preview(&String::from_utf8_lossy(&bytes));
            if !text.is_empty() {
                return Some(ClipboardPreview::Text(text));
            }
        }
    }

    // Image preview (with fast header-only PNG/WebP dimension detection)
    if let Some(img_mime) = types
        .iter()
        .find(|&&t| t == "image/png")
        .or_else(|| types.iter().find(|&&t| t == "image/webp"))
        .or_else(|| types.iter().find(|&&t| t.starts_with("image/")))
        .copied()
    {
        let label = if img_mime == "image/png" {
            read_wl_paste_prefix("image/png", 32)
                .and_then(|b| parse_png_dimensions(&b))
                .map(|(w, h)| format!("Image · {w}×{h}"))
                .unwrap_or_else(|| String::from("Image · PNG"))
        } else {
            let subtype = img_mime
                .strip_prefix("image/")
                .unwrap_or("Image")
                .split(';')
                .next()
                .unwrap_or("Image")
                .to_ascii_uppercase();
            format!("Image · {subtype}")
        };
        return Some(ClipboardPreview::Image(label));
    }

    None
}

fn read_wl_paste_prefix(mime: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let mut child = Command::new("wl-paste")
        .args(["--no-newline", "--type", mime])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut buf = Vec::with_capacity(max_bytes.min(512));
    let _ = stdout.by_ref().take(max_bytes as u64).read_to_end(&mut buf);
    drop(stdout);
    let _ = child.kill();
    let _ = child.wait();
    (!buf.is_empty()).then_some(buf)
}

fn is_sensitive_mime_list(types: &[&str]) -> bool {
    types.iter().any(|t| {
        let lower = t.to_ascii_lowercase();
        lower.contains("passwordmanagerhint")
            || lower.contains("keepassxc-secret")
            || lower.contains("bitwarden-secret")
            || lower == "x-kde-passwordmanagerhint"
    })
}

fn clean_clipboard_text_preview(raw: &str) -> String {
    let mut collapsed = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
        if collapsed.chars().count() >= 52 {
            break;
        }
    }
    collapsed.trim().to_owned()
}

fn summarize_uri_list(raw: &str) -> Option<String> {
    let uris: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    match uris.as_slice() {
        [] => None,
        [single] => {
            let name = single
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(single);
            let decoded: String = form_urlencoded::parse(name.as_bytes())
                .map(|(k, _)| k.into_owned())
                .next()
                .unwrap_or_else(|| name.to_owned());
            Some(if decoded.is_empty() {
                String::from("1 file")
            } else {
                decoded
            })
        }
        many => Some(format!("{} files", many.len())),
    }
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if bytes.len() < 24 || bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

fn is_upower_peripheral_path(obj_path: &str) -> bool {
    let Some(name) = obj_path.rsplit('/').next() else {
        return false;
    };
    if name.is_empty()
        || name == "DisplayDevice"
        || name.starts_with("line_power_")
        || name.starts_with("battery_BAT")
        || name.starts_with("battery_CMB")
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.contains("_dev_")
        || lower.contains("headset")
        || lower.contains("headphone")
        || lower.contains("mouse")
        || lower.contains("keyboard")
        || lower.contains("gaming")
        || lower.contains("ps_controller")
        || lower.contains("hidpp")
        || lower.contains("hid_")
        || lower.contains("bluetooth")
}

fn is_udev_peripheral_power_supply(chunk: &str) -> bool {
    let lower = chunk.to_ascii_lowercase();
    lower.contains("ps-controller")
        || lower.contains("hid-")
        || lower.contains("hidpp")
        || lower.contains("bluetooth")
        || lower.contains("sony_controller")
        || lower.contains("dualsense")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_upower_and_udev_peripheral_battery_paths() {
        assert!(!is_upower_peripheral_path(
            "/org/freedesktop/UPower/devices/battery_BAT0"
        ));
        assert!(!is_upower_peripheral_path(
            "/org/freedesktop/UPower/devices/line_power_ADP1"
        ));
        assert!(!is_upower_peripheral_path(
            "/org/freedesktop/UPower/devices/DisplayDevice"
        ));
        assert!(is_upower_peripheral_path(
            "/org/freedesktop/UPower/devices/headset_dev_AA_BB_CC_DD_EE_FF"
        ));
        assert!(is_upower_peripheral_path(
            "/org/freedesktop/UPower/devices/gaming_input_ps_controller_battery_11_22"
        ));
        assert!(is_upower_peripheral_path(
            "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0"
        ));

        assert!(is_udev_peripheral_power_supply(
            "UDEV  [123.4] change   /devices/.../power_supply/ps-controller-battery-aa:bb:cc (power_supply)\n"
        ));
        assert!(!is_udev_peripheral_power_supply(
            "UDEV  [123.4] change   /devices/LNXSYSTM:00/.../power_supply/BAT0 (power_supply)\n"
        ));
    }

    #[test]
    fn parses_pactl_json_sink_volume_and_headphones_detection() {
        let json = r#"[
            {
                "name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "description": "Family 17h/19h HD Audio Controller Analog Stereo",
                "mute": false,
                "active_port": "analog-output-speaker",
                "ports": [
                    { "name": "analog-output-speaker", "description": "Speaker" },
                    { "name": "analog-output-headphones", "description": "Headphones" }
                ],
                "volume": {
                    "front-left": { "value_percent": "64%" },
                    "front-right": { "value_percent": "64%" }
                },
                "properties": { "device.form_factor": "internal" }
            },
            {
                "name": "bluez_output.11_22_33_44_55_66.1",
                "description": "WH-1000XM5",
                "mute": true,
                "active_port": "headphone-output",
                "ports": [],
                "volume": {
                    "front-left": { "value_percent": "50%" },
                    "front-right": { "value_percent": "52%" }
                },
                "properties": { "device.bus": "bluetooth", "device.form_factor": "headset" }
            }
        ]"#;

        let spk = parse_pactl_sinks_json(json, "alsa_output.pci-0000_00_1f.3.analog-stereo").unwrap();
        assert_eq!(spk.label, "Speakers");
        assert!(!spk.is_headphones);
        assert_eq!(spk.volume_pct, 64);
        assert!(!spk.muted);

        let bt = parse_pactl_sinks_json(json, "bluez_output.11_22_33_44_55_66.1").unwrap();
        assert_eq!(bt.label, "WH-1000XM5");
        assert!(bt.is_headphones);
        assert_eq!(bt.volume_pct, 51);
        assert!(bt.muted);
    }

    #[test]
    fn formats_bytes_and_clipboard_helpers_cleanly() {
        assert_eq!(format_bytes_human(1_000_000_000_000), "1 TB");
        assert_eq!(format_bytes_human(32_000_000_000), "32 GB");
        assert_eq!(format_bytes_human(2_500_000_000), "2.5 GB");

        assert!(is_sensitive_mime_list(&["text/plain", "x-kde-passwordManagerHint"]));
        assert!(!is_sensitive_mime_list(&["text/plain;charset=utf-8"]));

        assert_eq!(
            clean_clipboard_text_preview("  cargo   build\n\t--release  "),
            "cargo build --release"
        );
        assert_eq!(
            summarize_uri_list("file:///home/user/photo.png\n").as_deref(),
            Some("photo.png")
        );
        assert_eq!(
            summarize_uri_list("file:///a.png\nfile:///b.png\n").as_deref(),
            Some("2 files")
        );

        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1920u32.to_be_bytes());
        png.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&png), Some((1920, 1080)));
    }
}
