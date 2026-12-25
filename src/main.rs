mod hyprland;
mod inhibit;
mod island;
mod localsend;
mod morph_ipc;
mod motion;
mod peer;
mod power_menu;
mod status;
mod system;
mod tray;
mod watchers;

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::OsString;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use gtk::{gdk, gio::DBusConnection, glib};
use reko_lib::appearance::{ConfigStore, ConfigWatcher, Palette, RekoConfig};
use reko_lib::island_peer::{IslandRole, IslandSlotState, MultiPeerWatcher};
use reko_lib::notification_history::{self, HistoryWatcher};

use crate::hyprland::{HyprEvent, HyprlandWatcher, WorkspaceState};
use crate::island::{Input, Island};
use crate::morph_ipc::{HandoffCallbacks, HandoffSession};
use crate::motion::ControlId;
use crate::status::{
    pill_audio_output, pill_brightness, pill_clipboard, pill_keyboard_brightness, pill_monitor,
    pill_power_profile, pill_usb, pill_volume, PowerProfile, StatusController, StatusPill,
    SystemEventTracker,
};
use crate::system::{
    launch_recircles_menu, poll_battery_wifi_bt, read_battery, read_initial_power_profile,
    read_initial_resources, read_power_profile, set_power_profile, summarize_notifications,
    BatteryStatus, BluetoothStatus, PowerProfileStatus, Radio, ResourceSampler, ResourceUsage,
    SystemSnapshot, WifiStatus,
};
use crate::tray::{TrayItem, TrayMenuPage, TrayWatcher};
use crate::watchers::{WatcherEvent, Watchers};

const USAGE: &str = "\
ReIsland — Dynamic Island workspace, clock & Quick Settings widget

Usage:
  reisland [--demo] [--no-animation]

Options:
  --demo              Run with simulated workspaces and system telemetry
  --no-animation      Disable spring transitions
  -h, --help          Print this help message
  -V, --version       Print the ReIsland version";

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Daemon { demo: bool, animation: bool },
    Help,
    Version,
}

fn parse_cli<I>(args: I) -> Result<CliCommand>
where
    I: IntoIterator<Item = OsString>,
{
    let mut demo = false;
    let mut animation = true;
    for arg in args {
        match arg.to_str() {
            Some("--demo") => demo = true,
            Some("--no-animation") => animation = false,
            Some("--help" | "-h") => return Ok(CliCommand::Help),
            Some("--version" | "-V") => return Ok(CliCommand::Version),
            _ => bail!("Unknown argument {:?}. Run `reisland --help` for usage.", arg),
        }
    }
    Ok(CliCommand::Daemon { demo, animation })
}

const RESOURCE_POLL_EXPANDED: Duration = Duration::from_secs(3);
const RESOURCE_POLL_COLLAPSED: Duration = Duration::from_secs(5);
const STORAGE_POLL_TTL: Duration = Duration::from_secs(30);
const RADIO_BATT_POLL_EXPANDED: Duration = Duration::from_secs(10);
const RADIO_BATT_POLL_COLLAPSED: Duration = Duration::from_secs(20);
const OPEN_RADIO_COOLDOWN: Duration = Duration::from_secs(2);
const CPU_WARMUP_DELAY: Duration = Duration::from_millis(250);

enum PollerCommand {
    ToggleRadio(Radio),
    SetPowerProfile(PowerProfile),
    SetExpanded(bool),
    RefreshRadios,
    RefreshBattery,
}

struct PollerUpdate {
    battery: BatteryStatus,
    wifi: WifiStatus,
    bluetooth: BluetoothStatus,
    power_profile: PowerProfileStatus,
    resources: ResourceUsage,
    error: Option<(Radio, String)>,
    power_profile_error: Option<String>,
}

struct SystemPoller {
    cmd: mpsc::Sender<PollerCommand>,
}

impl SystemPoller {
    fn start(on_update: impl Fn(PollerUpdate) + 'static) -> Self {
        let (cmd, requests) = mpsc::channel::<PollerCommand>();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PollerUpdate>();

        let _ = thread::Builder::new()
            .name("reisland-sys".into())
            .spawn(move || {
                let mut expanded = false;
                let mut sampler = ResourceSampler::new(Instant::now());
                let (mut battery, mut wifi, mut bluetooth, mut power_profile) =
                    poll_battery_wifi_bt();
                let now = Instant::now();
                let (mut resources, _) = sampler.sample(now, STORAGE_POLL_TTL, false);

                let mut last_radio_batt = now;
                let mut last_resources = now;
                let mut cpu_warmup_due: Option<Instant> = None;

                let mut last_sent = (
                    battery.clone(),
                    wifi.clone(),
                    bluetooth.clone(),
                    power_profile.clone(),
                    resources,
                );
                if tx
                    .send(PollerUpdate {
                        battery: battery.clone(),
                        wifi: wifi.clone(),
                        bluetooth: bluetooth.clone(),
                        power_profile: power_profile.clone(),
                        resources,
                        error: None,
                        power_profile_error: None,
                    })
                    .is_err()
                {
                    return;
                }

                loop {
                    let now = Instant::now();
                    let radio_interval = if expanded {
                        RADIO_BATT_POLL_EXPANDED
                    } else {
                        RADIO_BATT_POLL_COLLAPSED
                    };
                    let res_interval = if expanded {
                        RESOURCE_POLL_EXPANDED
                    } else {
                        RESOURCE_POLL_COLLAPSED
                    };
                    let mut next_wake =
                        (last_radio_batt + radio_interval).min(last_resources + res_interval);
                    if expanded {
                        if let Some(warmup) = cpu_warmup_due {
                            next_wake = next_wake.min(warmup);
                        }
                    }
                    let wait = next_wake.saturating_duration_since(now);

                    let mut error = None;
                    let mut power_profile_error = None;
                    let mut force_radio_poll = false;
                    let mut force_battery_poll = false;
                    let mut force_power_profile_poll = false;
                    let mut set_profile_ok: Option<PowerProfile> = None;
                    let mut expanded_opened = false;

                    let mut handle_cmd = |command: PollerCommand| match command {
                        PollerCommand::ToggleRadio(radio) => {
                            error = radio.toggle().err().map(|message| (radio, message));
                            force_radio_poll = true;
                        }
                        PollerCommand::SetPowerProfile(profile) => {
                            match set_power_profile(profile) {
                                Ok(()) => {
                                    power_profile_error = None;
                                    set_profile_ok = Some(profile);
                                }
                                Err(message) => {
                                    power_profile_error = Some(message);
                                    set_profile_ok = None;
                                }
                            }
                            force_power_profile_poll = true;
                        }
                        PollerCommand::SetExpanded(next_expanded) => {
                            if next_expanded != expanded {
                                expanded = next_expanded;
                                if expanded {
                                    expanded_opened = true;
                                } else {
                                    cpu_warmup_due = None;
                                }
                            }
                        }
                        PollerCommand::RefreshRadios => {
                            force_radio_poll = true;
                        }
                        PollerCommand::RefreshBattery => {
                            force_battery_poll = true;
                        }
                    };

                    match requests.recv_timeout(wait) {
                        Ok(command) => {
                            handle_cmd(command);
                            while let Ok(extra) = requests.try_recv() {
                                handle_cmd(extra);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }

                    let now = Instant::now();
                    let mut push_update = |battery: &BatteryStatus,
                                           wifi: &WifiStatus,
                                           bluetooth: &BluetoothStatus,
                                           power_profile: &PowerProfileStatus,
                                           resources: ResourceUsage,
                                           error: Option<(Radio, String)>,
                                           power_profile_error: Option<String>|
                     -> bool {
                        let current = (
                            battery.clone(),
                            wifi.clone(),
                            bluetooth.clone(),
                            power_profile.clone(),
                            resources,
                        );
                        if error.is_some()
                            || power_profile_error.is_some()
                            || current != last_sent
                        {
                            last_sent = current;
                            tx.send(PollerUpdate {
                                battery: battery.clone(),
                                wifi: wifi.clone(),
                                bluetooth: bluetooth.clone(),
                                power_profile: power_profile.clone(),
                                resources,
                                error,
                                power_profile_error,
                            })
                            .is_ok()
                        } else {
                            true
                        }
                    };

                    if expanded {
                        if cpu_warmup_due.is_some_and(|due| now >= due) {
                            cpu_warmup_due = None;
                            resources = sampler.sample_warmup(now);
                            last_resources = now;
                        } else if expanded_opened
                            || now.saturating_duration_since(last_resources)
                                >= RESOURCE_POLL_EXPANDED
                        {
                            // Refresh storage and GPU inventory immediately on menu open; reuse TTL during periodic ticks.
                            let storage_ttl = if expanded_opened {
                                Duration::ZERO
                            } else {
                                STORAGE_POLL_TTL
                            };
                            let (next_res, needs_warmup) = sampler.sample(now, storage_ttl, true);
                            resources = next_res;
                            last_resources = now;
                            if needs_warmup {
                                cpu_warmup_due = Some(now + CPU_WARMUP_DELAY);
                            }
                            if expanded_opened {
                                battery = read_battery();
                                // Push fast sysfs/proc/statvfs telemetry immediately before any nmcli/bluetoothctl subprocesses.
                                if !push_update(
                                    &battery,
                                    &wifi,
                                    &bluetooth,
                                    &power_profile,
                                    resources,
                                    None,
                                    None,
                                ) {
                                    return;
                                }
                            }
                        }
                    } else if now.saturating_duration_since(last_resources)
                        >= RESOURCE_POLL_COLLAPSED
                    {
                        // Lightweight `/proc` + `hwmon` sample while collapsed for thermal/memory spike detection.
                        let (next_res, _) = sampler.sample(now, STORAGE_POLL_TTL, false);
                        resources = next_res;
                        last_resources = now;
                    }

                    if force_battery_poll && !force_radio_poll {
                        battery = read_battery();
                    }

                    let radio_interval = if expanded {
                        RADIO_BATT_POLL_EXPANDED
                    } else {
                        RADIO_BATT_POLL_COLLAPSED
                    };
                    let refresh_radios_on_open = expanded_opened
                        && now.saturating_duration_since(last_radio_batt) >= OPEN_RADIO_COOLDOWN;
                    if force_radio_poll
                        || refresh_radios_on_open
                        || now.saturating_duration_since(last_radio_batt) >= radio_interval
                    {
                        let (b, w, bt, pp) = poll_battery_wifi_bt();
                        battery = b;
                        wifi = w;
                        bluetooth = bt;
                        power_profile = pp;
                        last_radio_batt = Instant::now();
                    } else if force_power_profile_poll {
                        power_profile = read_power_profile();
                    }
                    if let Some(prof) = set_profile_ok
                        && power_profile.active.is_none()
                    {
                        power_profile.apply_active(prof);
                    }

                    if !push_update(
                        &battery,
                        &wifi,
                        &bluetooth,
                        &power_profile,
                        resources,
                        error,
                        power_profile_error,
                    ) {
                        return;
                    }
                }
            });

        glib::MainContext::default().spawn_local(async move {
            while let Some(update) = rx.recv().await {
                on_update(update);
            }
        });

        Self { cmd }
    }

    fn toggle_radio(&self, radio: Radio) -> bool {
        self.cmd.send(PollerCommand::ToggleRadio(radio)).is_ok()
    }

    fn set_power_profile(&self, profile: PowerProfile) -> bool {
        self.cmd
            .send(PollerCommand::SetPowerProfile(profile))
            .is_ok()
    }

    fn set_expanded(&self, expanded: bool) {
        let _ = self.cmd.send(PollerCommand::SetExpanded(expanded));
    }

    fn refresh_radios(&self) {
        let _ = self.cmd.send(PollerCommand::RefreshRadios);
    }

    fn refresh_battery(&self) {
        let _ = self.cmd.send(PollerCommand::RefreshBattery);
    }
}

pub struct App {
    demo: bool,
    island: Rc<Island>,
    workspaces: RefCell<WorkspaceState>,
    system: RefCell<SystemSnapshot>,
    caffeine_active: Cell<bool>,
    status_ctrl: RefCell<StatusController>,
    event_tracker: RefCell<SystemEventTracker>,
    status_expiry_timer: RefCell<Option<glib::SourceId>>,
    radio_refresh_timer: RefCell<Option<glib::SourceId>>,
    store: Option<ConfigStore>,
    bus: Option<DBusConnection>,
    control_registered: Cell<bool>,
    _peer_watcher: RefCell<Option<MultiPeerWatcher>>,
    hypr: RefCell<Option<HyprlandWatcher>>,
    system_poller: RefCell<Option<SystemPoller>>,
    watchers: RefCell<Option<Watchers>>,
    tray_watcher: RefCell<Option<TrayWatcher>>,
    localsend: RefCell<Option<Rc<localsend::Client>>>,
    _notif_watcher: RefCell<Option<HistoryWatcher>>,
    _config_watcher: RefCell<Option<ConfigWatcher>>,
    reload_timer: RefCell<Option<glib::SourceId>>,
    clock_timer: RefCell<Option<glib::SourceId>>,
    handoff: RefCell<Option<HandoffSession>>,
}

impl App {
    pub fn island_slot_state(&self) -> IslandSlotState {
        self.island.slot_state()
    }

    fn emit_island_slot_state(&self, state: IslandSlotState) {
        if self.control_registered.get() {
            if let Some(conn) = &self.bus {
                peer::emit_island_state_changed(conn, state);
            }
        }
    }

    fn handle_input(self: &Rc<Self>, input: Input) {
        match input {
            Input::SwitchWorkspace(id) => {
                if self.demo {
                    if self.workspaces.borrow().active != id {
                        self.apply_workspaces(
                            WorkspaceState::normalized(WorkspaceState::demo().ids, id),
                            true,
                        );
                    }
                } else if let Some(hypr) = self.hypr.borrow().as_ref() {
                    let _ = hypr.switch_workspace(id);
                }
            }
            Input::StepWorkspace(delta) => {
                let target = self.workspaces.borrow().step_target(delta);
                if target != self.workspaces.borrow().active {
                    self.handle_input(Input::SwitchWorkspace(target));
                }
            }
            Input::ToggleCaffeine => {
                let next = !self.caffeine_active.get();
                self.caffeine_active.set(next);
                self.island.set_caffeine(next);
            }
            Input::ToggleRadio(radio) => {
                if self.demo {
                    let snapshot = {
                        let mut system = self.system.borrow_mut();
                        system.toggle_demo_radio(radio);
                        system.clone()
                    };
                    self.island.set_system(snapshot.clone());
                    self.apply_system_events(&snapshot);
                } else if !self
                    .system_poller
                    .borrow()
                    .as_ref()
                    .is_some_and(|poller| poller.toggle_radio(radio))
                {
                    self.show_radio_error(radio, String::from("Radio control unavailable"));
                }
            }
            Input::SetPowerProfile(profile) => {
                self.island.clear_power_profile_error();
                if self.demo {
                    let snapshot = {
                        let mut system = self.system.borrow_mut();
                        system.set_demo_power_profile(profile);
                        system.clone()
                    };
                    self.island.set_system(snapshot);
                    self.push_status(pill_power_profile(profile));
                } else {
                    let already_active = {
                        let sys = self.system.borrow();
                        sys.power_profile.available && sys.power_profile.active == Some(profile)
                    };
                    if already_active {
                        return;
                    }
                    let optimistic = {
                        let mut sys = self.system.borrow_mut();
                        if sys.power_profile.available {
                            sys.power_profile.active = Some(profile);
                            Some(sys.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(snapshot) = optimistic {
                        self.island.set_system(snapshot);
                    }
                    if !self
                        .system_poller
                        .borrow()
                        .as_ref()
                        .is_some_and(|poller| poller.set_power_profile(profile))
                    {
                        self.island.show_inline_error(
                            ControlId::PowerProfile(0),
                            String::from("Power profiles unavailable"),
                        );
                    }
                }
            }
            Input::ExpandedChanged(expanded) => {
                if let Some(poller) = self.system_poller.borrow().as_ref() {
                    poller.set_expanded(expanded);
                }
            }
            Input::LaunchReCircles(menu, ctrl) => {
                self.launch_recircles_with_morph(menu, ctrl, None);
            }
            Input::OpenPowerMenu => {
                self.open_power_menu();
            }
            Input::OpenDevices => {
                if let Some(client) = self.localsend.borrow().as_ref().filter(|c| c.discover()) {
                    self.island.show_devices(client.peers());
                } else {
                    self.island.show_inline_error(
                        ControlId::LocalSend,
                        if self.demo {
                            "LocalSend is disabled in demo mode"
                        } else {
                            "LocalSend service unavailable"
                        }
                        .into(),
                    );
                }
            }
            Input::PickFiles(peer) => {
                self.launch_recircles_with_morph("pick-files", ControlId::LocalSend, Some(peer));
            }
            Input::Decide(id, accept) => {
                if let Some(client) = self.localsend.borrow().as_ref() {
                    client.decide(id, accept);
                }
            }
            Input::TrayActivate(service_id, x, y) => {
                if self.demo {
                    let title = TrayItem::demo_items()
                        .into_iter()
                        .find(|i| i.service_id == service_id)
                        .map(|i| i.display_name())
                        .unwrap_or_else(|| String::from("Tray app"));
                    self.island
                        .open_tray_menu(TrayMenuPage::demo_menu(&service_id, &title, 0), false);
                } else if let Some(tray) = self.tray_watcher.borrow().as_ref() {
                    tray.activate(&service_id, x, y);
                }
            }
            Input::TraySecondaryActivate(service_id, x, y) => {
                if let Some(tray) = self.tray_watcher.borrow().as_ref() {
                    tray.secondary_activate(&service_id, x, y);
                }
            }
            Input::TrayContextMenu(service_id, x, y) => {
                if let Some(tray) = self.tray_watcher.borrow().as_ref() {
                    tray.context_menu(&service_id, x, y);
                }
            }
            Input::TrayScroll {
                service_id,
                delta,
                horizontal,
            } => {
                if let Some(tray) = self.tray_watcher.borrow().as_ref() {
                    tray.scroll(&service_id, delta, horizontal);
                }
            }
            Input::TrayOpenMenu {
                service_id,
                parent_id,
                title,
                push_submenu,
            } => {
                if self.demo {
                    self.island.open_tray_menu(
                        TrayMenuPage::demo_menu(&service_id, &title, parent_id),
                        push_submenu,
                    );
                } else if let Some(tray) = self.tray_watcher.borrow().as_ref() {
                    let weak = Rc::downgrade(self);
                    tray.fetch_menu(&service_id, parent_id, title, move |res| {
                        let Some(app) = weak.upgrade() else {
                            return;
                        };
                        match res {
                            Ok(page) => app.island.open_tray_menu(page, push_submenu),
                            Err(err) => app.island.show_tray_error(err),
                        }
                    });
                }
            }
            Input::TrayMenuClick {
                service_id,
                item_id,
            } => {
                if let Some(tray) = self.tray_watcher.borrow().as_ref() {
                    tray.click_menu_item(&service_id, item_id);
                }
            }
            Input::SlotChanged(state) => {
                self.emit_island_slot_state(state);
            }
        }
    }

    fn open_power_menu(self: &Rc<Self>) {
        let config_dir = self
            .store
            .as_ref()
            .map(|s| s.dir().to_path_buf())
            .or_else(|| ConfigStore::open().ok().map(|s| s.dir().to_path_buf()));
        let Some(dir) = config_dir else {
            self.island
                .show_inline_error(ControlId::Power, String::from("Config dir unavailable"));
            return;
        };
        let palette = self.island.current_palette();
        if let Err(err) = power_menu::ensure_menu(&dir, &palette) {
            eprintln!("ReIsland: could not prepare custom power menu: {err}");
            self.island
                .show_inline_error(ControlId::Power, String::from("Power menu error"));
            return;
        }
        self.launch_recircles_with_morph(power_menu::POWER_MENU_NAME, ControlId::Power, None);
    }

    fn launch_recircles_with_morph(
        self: &Rc<Self>,
        menu: &'static str,
        ctrl: ControlId,
        recipient: Option<localsend::Peer>,
    ) {
        if self.island.is_handoff_active()
            && self
                .handoff
                .borrow()
                .as_ref()
                .is_some_and(|s| !s.is_finished())
        {
            return;
        }
        let from_rect = self.island.current_global_rect();
        let pill_rect = self.island.resting_pill_global_rect();
        let animate = self.island.animations_enabled();

        let weak_hide = Rc::downgrade(self);
        let weak_close = Rc::downgrade(self);
        let weak_reveal = Rc::downgrade(self);
        let weak_abort = Rc::downgrade(self);
        let callbacks = HandoffCallbacks {
            on_hide: Box::new(move || {
                if let Some(app) = weak_hide.upgrade() {
                    app.island.hide_for_recircles();
                }
            }),
            on_closing: Box::new(move || {
                weak_close
                    .upgrade()
                    .map(|app| app.island.prepare_return_from_recircles())
                    .unwrap_or(pill_rect)
            }),
            on_reveal: Box::new(move |ack| {
                if let Some(app) = weak_reveal.upgrade() {
                    app.island.reveal_from_recircles(ack);
                }
            }),
            on_aborted: Box::new(move |exit_code| {
                if let Some(app) = weak_abort.upgrade() {
                    app.island.restore_after_recircles_abort();
                    if let Some(code) = exit_code.filter(|&c| c != 0) {
                        eprintln!("ReIsland: recircles exited with status {code}");
                        if menu == "pick-files" {
                            app.island.show_inline_error(
                                ctrl,
                                "ReCircles file picker unavailable".into(),
                            );
                        } else if ctrl == ControlId::Power {
                            app.island
                                .show_inline_error(ctrl, "Power menu unavailable".into());
                        }
                    }
                }
            }),
        };

        match HandoffSession::prepare(from_rect, pill_rect, animate, callbacks) {
            Ok((session, morph_env)) => match launch_recircles_menu(menu, Some(&morph_env)) {
                Ok(mut child) => {
                    self.read_file_choice(&mut child, recipient);
                    session.attach_child(child);
                    *self.handoff.borrow_mut() = Some(session);
                    self.island.begin_recircles_handoff();
                }
                Err(err) => {
                    drop(session);
                    self.island.show_inline_error(ctrl, err);
                }
            },
            Err(err) => {
                eprintln!("ReIsland: could not prepare ReCircles morph socket: {err}");
                match launch_recircles_menu(menu, None) {
                    Ok(mut child) => {
                        self.read_file_choice(&mut child, recipient);
                        thread::spawn(move || child.wait());
                        self.island.restore_after_recircles_abort();
                    }
                    Err(spawn_err) => self.island.show_inline_error(ctrl, spawn_err),
                }
            }
        }
    }

    fn read_file_choice(
        self: &Rc<Self>,
        child: &mut std::process::Child,
        recipient: Option<localsend::Peer>,
    ) {
        use std::{io::Read, os::unix::ffi::OsStringExt, path::PathBuf};
        let (Some(peer), Some(mut stdout)) = (recipient, child.stdout.take()) else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let paths = gtk::gio::spawn_blocking(move || {
                let mut bytes = Vec::new();
                stdout.read_to_end(&mut bytes)?;
                let paths = bytes
                    .split_inclusive(|&b| b == 0)
                    .map(|s| {
                        s.strip_suffix(&[0])
                            .map(|b| PathBuf::from(OsString::from_vec(b.to_vec())))
                    })
                    .collect::<Option<Vec<_>>>()
                    .context("Incomplete file selection")?;
                anyhow::Ok(paths)
            })
            .await;
            if let Some(app) = weak.upgrade() {
                match paths {
                    Ok(Ok(files)) if files.is_empty() => (),
                    Ok(Ok(files)) => {
                        if let Some(c) = app.localsend.borrow().as_ref() {
                            c.send(peer, files)
                        }
                    }
                    _ => app.island.show_inline_error(
                        ControlId::LocalSend,
                        "Could not read selected files".into(),
                    ),
                }
            }
        });
    }

    fn start_localsend(self: &Rc<Self>) {
        let client = Rc::new(localsend::Client::start());
        *self.localsend.borrow_mut() = Some(client.clone());
        let weak = Rc::downgrade(self);
        let mut notify_rx = client.take_notifier();
        glib::MainContext::default().spawn_local(async move {
            let sync = |app: &Rc<App>, client: &localsend::Client| {
                app.island.set_transfer(client.transfer());
                if app.island.devices_open() {
                    app.island.show_devices(client.peers());
                }
                if let Some(error) = client.error() {
                    app.island.show_inline_error(ControlId::LocalSend, error);
                }
            };
            if let Some(app) = weak.upgrade() {
                sync(&app, &client);
            } else {
                return;
            }
            let Some(ref mut rx) = notify_rx else {
                return;
            };
            while rx.changed().await.is_ok() {
                let Some(app) = weak.upgrade() else {
                    break;
                };
                sync(&app, &client);
            }
        });
    }

    fn show_radio_error(&self, radio: Radio, message: String) {
        let control = match radio {
            Radio::Wifi => ControlId::Wifi,
            Radio::Bluetooth => ControlId::Bluetooth,
        };
        self.island.show_inline_error(control, message);
    }

    fn apply_workspaces(&self, next: WorkspaceState, flash_clock: bool) {
        *self.workspaces.borrow_mut() = next.clone();
        self.island.set_workspaces(next, flash_clock);
    }

    fn handle_hypr_event(self: &Rc<Self>, event: HyprEvent) {
        match event {
            HyprEvent::Workspaces(ws) => self.apply_workspaces(ws, true),
            HyprEvent::MonitorAdded(info) => self.push_status(pill_monitor(true, &info)),
            HyprEvent::MonitorRemoved(info) => self.push_status(pill_monitor(false, &info)),
        }
    }

    fn handle_watcher_event(self: &Rc<Self>, event: WatcherEvent) {
        match event {
            WatcherEvent::RefreshRadios => self.schedule_radio_refresh(),
            WatcherEvent::RefreshBattery => {
                if let Some(poller) = self.system_poller.borrow().as_ref() {
                    poller.refresh_battery();
                }
            }
            WatcherEvent::PowerProfile(profile) => {
                let snapshot = {
                    let mut sys = self.system.borrow_mut();
                    sys.power_profile.apply_active(profile);
                    sys.clone()
                };
                self.island.set_system(snapshot);
                self.push_status(pill_power_profile(profile));
            }
            WatcherEvent::Volume {
                percent,
                muted,
                sink_label,
            } => self.push_status(pill_volume(percent, muted, &sink_label)),
            WatcherEvent::AudioOutput {
                label,
                is_headphones,
            } => self.push_status(pill_audio_output(&label, is_headphones)),
            WatcherEvent::ScreenBrightness { percent } => {
                self.push_status(pill_brightness(percent));
            }
            WatcherEvent::KeyboardBrightness { current, max } => {
                self.push_status(pill_keyboard_brightness(current, max));
            }
            WatcherEvent::UsbStorage {
                mounted,
                label,
                size_hint,
            } => self.push_status(pill_usb(mounted, &label, size_hint.as_deref())),
            WatcherEvent::Clipboard(preview) => self.push_status(pill_clipboard(preview)),
        }
    }

    fn schedule_radio_refresh(self: &Rc<Self>) {
        if self.radio_refresh_timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let src = glib::timeout_add_local_once(Duration::from_millis(120), move || {
            if let Some(app) = weak.upgrade() {
                app.radio_refresh_timer.borrow_mut().take();
                if let Some(poller) = app.system_poller.borrow().as_ref() {
                    poller.refresh_radios();
                }
            }
        });
        *self.radio_refresh_timer.borrow_mut() = Some(src);
    }

    fn push_status(self: &Rc<Self>, pill: StatusPill) {
        let now = Instant::now();
        self.status_ctrl.borrow_mut().push(pill, now);
        self.sync_active_status();
    }

    fn apply_system_events(self: &Rc<Self>, snapshot: &SystemSnapshot) {
        let now = Instant::now();
        let delta = self.event_tracker.borrow_mut().update(snapshot, now);
        if delta.clear.is_empty() && delta.push.is_empty() {
            return;
        }
        {
            let mut ctrl = self.status_ctrl.borrow_mut();
            for key in delta.clear {
                ctrl.clear(key);
            }
            for pill in delta.push {
                ctrl.push(pill, now);
            }
        }
        self.sync_active_status();
    }

    fn sync_active_status(self: &Rc<Self>) {
        if let Some(prev) = self.status_expiry_timer.borrow_mut().take() {
            prev.remove();
        }
        let now = Instant::now();
        let (active, next_expiry) = {
            let mut ctrl = self.status_ctrl.borrow_mut();
            ctrl.prune_expired(now);
            (ctrl.active(now).cloned(), ctrl.next_expiry(now))
        };
        self.island.set_status_pill(active);

        if let Some(expiry) = next_expiry {
            let delay = expiry
                .saturating_duration_since(now)
                .max(Duration::from_millis(16));
            let weak = Rc::downgrade(self);
            let src = glib::timeout_add_local_once(delay, move || {
                if let Some(app) = weak.upgrade() {
                    app.status_expiry_timer.borrow_mut().take();
                    app.sync_active_status();
                }
            });
            *self.status_expiry_timer.borrow_mut() = Some(src);
        }
    }

    fn apply_poller_update(self: &Rc<Self>, update: PollerUpdate) {
        let mut sys = self.system.borrow_mut();
        sys.battery = update.battery;
        sys.wifi = update.wifi;
        sys.bluetooth = update.bluetooth;
        sys.power_profile = update.power_profile;
        sys.resources = update.resources;
        let snapshot = sys.clone();
        drop(sys);
        self.island.set_system(snapshot.clone());
        self.apply_system_events(&snapshot);
        if let Some((radio, message)) = update.error {
            self.show_radio_error(radio, message);
        }
        if let Some(message) = update.power_profile_error {
            self.island
                .show_inline_error(ControlId::PowerProfile(0), message);
        }
    }

    fn refresh_notifications(self: &Rc<Self>) {
        if self.demo {
            return;
        }
        let Some(ref conn) = self.bus else {
            let notif = summarize_notifications(false, &[]);
            let mut sys = self.system.borrow_mut();
            sys.notifications = notif;
            let snapshot = sys.clone();
            drop(sys);
            self.island.set_system(snapshot);
            return;
        };
        let weak = Rc::downgrade(self);
        let conn_list = conn.clone();
        notification_history::is_running_on_async(conn, move |running| {
            if !running {
                if let Some(app) = weak.upgrade() {
                    let notif = summarize_notifications(false, &[]);
                    let mut sys = app.system.borrow_mut();
                    sys.notifications = notif;
                    let snapshot = sys.clone();
                    drop(sys);
                    app.island.set_system(snapshot);
                }
                return;
            }
            notification_history::list_on_async(&conn_list, false, move |res| {
                if let Some(app) = weak.upgrade() {
                    let entries = res.unwrap_or_default();
                    let notif = summarize_notifications(true, &entries);
                    let mut sys = app.system.borrow_mut();
                    sys.notifications = notif;
                    let snapshot = sys.clone();
                    drop(sys);
                    app.island.set_system(snapshot);
                }
            });
        });
    }

    fn schedule_config_reload(self: &Rc<Self>) {
        let mut slot = self.reload_timer.borrow_mut();
        if let Some(prev) = slot.take() {
            prev.remove();
        }
        let weak = Rc::downgrade(self);
        let src = glib::timeout_add_local_once(Duration::from_millis(60), move || {
            if let Some(app) = weak.upgrade() {
                app.reload_timer.borrow_mut().take();
                app.reload_config();
            }
        });
        *slot = Some(src);
    }

    fn reload_config(&self) {
        let Some(store) = &self.store else {
            return;
        };
        match store.load_config() {
            Ok((cfg, palette)) => {
                self.island.apply_config(&cfg.appearance, palette);
                if let Err(err) = power_menu::sync_icons(store.dir(), &palette) {
                    eprintln!("ReIsland: could not refresh power menu icons: {err}");
                }
            }
            Err(err) => eprintln!("ReIsland: {err}"),
        }
    }

    fn watch_config(self: &Rc<Self>) {
        let Some(store) = &self.store else {
            return;
        };
        let weak = Rc::downgrade(self);
        let watcher = ConfigWatcher::watch(store, move || {
            if let Some(app) = weak.upgrade() {
                app.schedule_config_reload();
            }
        });
        *self._config_watcher.borrow_mut() = Some(watcher);
    }

    fn start_clock(self: &Rc<Self>) {
        self.schedule_next_clock_tick();
    }

    fn schedule_next_clock_tick(self: &Rc<Self>) {
        let delay_ms = glib::DateTime::now_local()
            .ok()
            .map(|now| {
                let rem_secs = (60 - now.second()).max(1) as u64;
                let sub_ms = (now.microsecond() / 1_000).clamp(0, 999) as u64;
                rem_secs.saturating_mul(1_000).saturating_sub(sub_ms) + 40
            })
            .unwrap_or(1_000)
            .clamp(250, 61_000);
        let weak = Rc::downgrade(self);
        let src = glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            if let Some(app) = weak.upgrade() {
                app.clock_timer.borrow_mut().take();
                app.island.update_clock();
                app.schedule_next_clock_tick();
            }
        });
        *self.clock_timer.borrow_mut() = Some(src);
    }

    fn shutdown(&self) {
        self.emit_island_slot_state(IslandSlotState::HIDDEN);
        self.handoff.borrow_mut().take();
        if let Some(t) = self.reload_timer.borrow_mut().take() {
            t.remove();
        }
        if let Some(t) = self.clock_timer.borrow_mut().take() {
            t.remove();
        }
        if let Some(t) = self.status_expiry_timer.borrow_mut().take() {
            t.remove();
        }
        if let Some(t) = self.radio_refresh_timer.borrow_mut().take() {
            t.remove();
        }
        self._config_watcher.borrow_mut().take();
        self._notif_watcher.borrow_mut().take();
        self._peer_watcher.borrow_mut().take();
        self.tray_watcher.borrow_mut().take();
        self.watchers.borrow_mut().take();
        self.system_poller.borrow_mut().take();
        if let Some(client) = self.localsend.borrow_mut().take() {
            client.shutdown();
        }
        self.hypr.borrow_mut().take();
        self.island.shutdown();
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ReIsland: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    match parse_cli(std::env::args_os().skip(1))? {
        CliCommand::Help => {
            println!("{USAGE}");
            Ok(())
        }
        CliCommand::Version => {
            println!("ReIsland {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        CliCommand::Daemon { demo, animation } => run_daemon(demo, animation),
    }
}

fn run_daemon(demo: bool, animation: bool) -> Result<()> {
    let (store, reko_cfg, palette) = match ConfigStore::open() {
        Ok(store) => match store.load_config() {
            Ok((cfg, palette)) => (Some(store), cfg, palette),
            Err(err) => {
                eprintln!("ReIsland: {err}; using default appearance");
                (Some(store), RekoConfig::default(), Palette::default())
            }
        },
        Err(err) => {
            eprintln!("ReIsland: {err}; using default appearance");
            (None, RekoConfig::default(), Palette::default())
        }
    };

    if let Some(ref store) = store {
        if let Err(err) = power_menu::ensure_menu(store.dir(), &palette) {
            eprintln!("ReIsland: could not initialize custom power menu: {err}");
        }
    }

    gdk::set_allowed_backends("wayland");
    gtk::init().context("Could not open a GTK window. Start ReIsland from a Wayland session.")?;
    if !gtk_layer_shell::is_supported() {
        bail!("The compositor does not support the Wayland layer-shell protocol.");
    }
    reko_lib::wayland_blur::Blur::prewarm();
    let screen = gdk::Screen::default().context("Wayland session has no display")?;
    let bus_conn = if demo {
        peer::connect_session().ok()
    } else {
        Some(peer::connect_session()?)
    };

    let owner = Rc::new(OnceCell::<std::rc::Weak<App>>::new());
    let input = {
        let owner = Rc::clone(&owner);
        Rc::new(move |event: Input| {
            let Some(app) = owner.get().cloned() else {
                return;
            };
            glib::idle_add_local_once(move || {
                if let Some(app) = app.upgrade() {
                    app.handle_input(event);
                }
            });
        })
    };

    let (hypr_watcher, initial_workspaces) = if demo {
        (None, WorkspaceState::demo())
    } else {
        let owner_ws = Rc::clone(&owner);
        let (watcher, ws) = HyprlandWatcher::start(move |event| {
            if let Some(app) = owner_ws.get().and_then(std::rc::Weak::upgrade) {
                app.handle_hypr_event(event);
            }
        });
        (Some(watcher), ws)
    };

    let initial_system = if demo {
        SystemSnapshot::demo()
    } else {
        SystemSnapshot {
            battery: system::read_battery(),
            power_profile: read_initial_power_profile(),
            resources: read_initial_resources(),
            ..Default::default()
        }
    };

    let island = Island::new(
        &screen,
        animation,
        &reko_cfg.appearance,
        palette,
        initial_workspaces.clone(),
        initial_system.clone(),
        input,
    )?;

    let mut initial_tracker = SystemEventTracker::default();
    if demo {
        // Demo starts directly with full simulated telemetry; live mode seeds on the first real poll.
        let _ = initial_tracker.seed(&initial_system);
    }

    let app = Rc::new(App {
        demo,
        island,
        workspaces: RefCell::new(initial_workspaces),
        system: RefCell::new(initial_system),
        caffeine_active: Cell::new(false),
        status_ctrl: RefCell::new(StatusController::default()),
        event_tracker: RefCell::new(initial_tracker),
        status_expiry_timer: RefCell::new(None),
        radio_refresh_timer: RefCell::new(None),
        store,
        bus: bus_conn,
        control_registered: Cell::new(false),
        _peer_watcher: RefCell::new(None),
        hypr: RefCell::new(hypr_watcher),
        system_poller: RefCell::new(None),
        watchers: RefCell::new(None),
        tray_watcher: RefCell::new(None),
        localsend: RefCell::new(None),
        _notif_watcher: RefCell::new(None),
        _config_watcher: RefCell::new(None),
        reload_timer: RefCell::new(None),
        clock_timer: RefCell::new(None),
        handoff: RefCell::new(None),
    });
    owner
        .set(Rc::downgrade(&app))
        .expect("App is initialized once");

    app.watch_config();
    app.start_clock();

    if let Some(connection) = &app.bus {
        let registered = peer::register_control(connection, &app, !demo)
            .context("Could not start ReIsland control service")?;
        app.control_registered.set(registered);
        if registered {
            app.emit_island_slot_state(app.island_slot_state());
        }

        let weak_peer_app = Rc::downgrade(&app);
        let peer_watcher =
            MultiPeerWatcher::connect_for_role(connection, IslandRole::Reisland, move |peers| {
                if let Some(app) = weak_peer_app.upgrade() {
                    app.island.set_peers(peers);
                }
            });
        app.island.set_peers(&peer_watcher.states());
        *app._peer_watcher.borrow_mut() = Some(peer_watcher);
    }

    if demo {
        app.island.set_tray_items(TrayItem::demo_items());
    } else {
        app.start_localsend();
        app.refresh_notifications();

        if let Some(connection) = &app.bus {
            let weak_tray = Rc::downgrade(&app);
            let weak_tray_err = Rc::downgrade(&app);
            let tray_watcher = TrayWatcher::start(
                connection,
                move |items| {
                    if let Some(app) = weak_tray.upgrade() {
                        app.island.set_tray_items(items);
                    }
                },
                move |err| {
                    if let Some(app) = weak_tray_err.upgrade() {
                        app.island.show_tray_error(err);
                    }
                },
            );
            *app.tray_watcher.borrow_mut() = Some(tray_watcher);
        }

        let weak_poll = Rc::downgrade(&app);
        let poller = SystemPoller::start(move |update| {
            if let Some(app) = weak_poll.upgrade() {
                app.apply_poller_update(update);
            }
        });
        *app.system_poller.borrow_mut() = Some(poller);

        let weak_watch = Rc::downgrade(&app);
        let watchers = Watchers::start(move |event| {
            if let Some(app) = weak_watch.upgrade() {
                app.handle_watcher_event(event);
            }
        });
        *app.watchers.borrow_mut() = Some(watchers);

        let weak_h = Rc::downgrade(&app);
        let weak_r = Rc::downgrade(&app);
        let on_history = move |_count: u32| {
            if let Some(app) = weak_h.upgrade() {
                app.refresh_notifications();
            }
        };
        let on_running = move |_running: bool| {
            if let Some(app) = weak_r.upgrade() {
                app.refresh_notifications();
            }
        };
        let notif_watcher = match &app.bus {
            Some(connection) => {
                Some(HistoryWatcher::connect_on(connection, on_history, on_running))
            }
            None => HistoryWatcher::connect(on_history, on_running),
        };
        *app._notif_watcher.borrow_mut() = notif_watcher;
    }

    glib::unix_signal_add_local_once(libc::SIGINT, gtk::main_quit);
    glib::unix_signal_add_local_once(libc::SIGTERM, gtk::main_quit);

    gtk::main();
    app.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliCommand> {
        parse_cli(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_cli_flags() {
        assert_eq!(
            parse(&[]).unwrap(),
            CliCommand::Daemon {
                demo: false,
                animation: true
            }
        );
        assert_eq!(
            parse(&["--demo", "--no-animation"]).unwrap(),
            CliCommand::Daemon {
                demo: true,
                animation: false
            }
        );
        assert_eq!(parse(&["-h"]).unwrap(), CliCommand::Help);
        assert_eq!(parse(&["--version"]).unwrap(), CliCommand::Version);
        assert!(parse(&["--nope"]).is_err());
    }
}
