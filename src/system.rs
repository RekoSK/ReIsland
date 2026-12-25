//! Lightweight system telemetry (Battery, CPU, RAM, Storage, Temp, GPU, Fan, Wi-Fi, Bluetooth,
//! Notifications) and detached `recircles --run <menu>` launcher.

use std::collections::HashMap;
use std::env;
use std::ffi::{CStr, CString, c_char, c_uint, c_void};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gtk::gio::{self, DBusCallFlags};
use gtk::glib::Variant;
use gtk::prelude::ToVariant;
use reko_lib::notification_history::HistoryEntry;

use crate::status::PowerProfile;

#[derive(Clone, Copy)]
pub enum Radio {
    Wifi,
    Bluetooth,
}

impl Radio {
    pub fn toggle(self) -> Result<(), String> {
        let (enabled, label) = match self {
            Self::Wifi => (wifi_enabled(), "Wi-Fi"),
            Self::Bluetooth => (bluetooth_powered(), "Bluetooth"),
        };
        let enabled = enabled.ok_or_else(|| format!("{label} unavailable"))?;
        let action = if enabled { "off" } else { "on" };
        let result = match self {
            Self::Wifi => run_stdout("nmcli", &["radio", "wifi", action]),
            Self::Bluetooth => run_stdout("bluetoothctl", &["power", action]),
        };
        let updated = match self {
            Self::Wifi => wifi_enabled(),
            Self::Bluetooth => bluetooth_powered(),
        };
        if result.is_none() || updated != Some(!enabled) {
            return Err(format!("Could not turn {label} {action}"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiStatus {
    pub enabled: bool,
    pub connected: bool,
    pub wired: bool,
    pub label: String,
    pub detail: String,
}

impl Default for WifiStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            connected: false,
            wired: false,
            label: String::from("Wi-Fi"),
            detail: String::from("Disconnected"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BluetoothDeviceKind {
    Headphones,
    Earbuds,
    Controller,
    Mouse,
    Keyboard,
    Speaker,
    #[default]
    Generic,
}

impl BluetoothDeviceKind {
    /// Classify a Bluetooth device into a thematic icon category using both its
    /// BlueZ `Icon` hint and model/alias name heuristics.
    pub fn from_bluez(icon: Option<&str>, name: &str) -> Self {
        let lower_name = name.trim().to_ascii_lowercase();

        // Check specific model/product name cues first so earbuds aren't collapsed into
        // generic over-ear `audio-headset` icons.
        const EARBUD_HINTS: [&str; 12] = [
            "airpods",
            "earbud",
            "earphone",
            "galaxy buds",
            "pixel buds",
            "nothing ear",
            "wf-1000",
            "wf-c",
            "freebuds",
            "jabra elite",
            "buds",
            "pods",
        ];
        if !lower_name.contains("airpods max")
            && EARBUD_HINTS.iter().any(|h| lower_name.contains(h))
        {
            return Self::Earbuds;
        }

        const CONTROLLER_HINTS: [&str; 10] = [
            "dualsense",
            "dualshock",
            "wireless controller",
            "xbox",
            "gamepad",
            "joy-con",
            "pro controller",
            "8bitdo",
            "controller",
            "stadia",
        ];
        if CONTROLLER_HINTS.iter().any(|h| lower_name.contains(h)) {
            return Self::Controller;
        }

        const MOUSE_HINTS: [&str; 11] = [
            "mouse",
            "mx master",
            "mx anywhere",
            "mx vertical",
            "mx ergo",
            "trackpad",
            "trackball",
            "viper",
            "deathadder",
            "superlight",
            "basilisk",
        ];
        if MOUSE_HINTS.iter().any(|h| lower_name.contains(h)) {
            return Self::Mouse;
        }

        const KEYBOARD_HINTS: [&str; 8] = [
            "keyboard",
            "keychron",
            "mx keys",
            "hhkb",
            "nuphy",
            "anne pro",
            "numpad",
            "k380",
        ];
        if KEYBOARD_HINTS.iter().any(|h| lower_name.contains(h)) {
            return Self::Keyboard;
        }

        const SPEAKER_HINTS: [&str; 13] = [
            "speaker",
            "soundlink",
            "soundbar",
            "jbl flip",
            "jbl charge",
            "jbl clip",
            "jbl go",
            "jbl pulse",
            "jbl xtreme",
            "boombox",
            "megaboom",
            "wonderboom",
            "marshall",
        ];
        if SPEAKER_HINTS.iter().any(|h| lower_name.contains(h)) {
            return Self::Speaker;
        }

        const HEADPHONE_HINTS: [&str; 10] = [
            "headphone",
            "headset",
            "wh-1000",
            "wh-ch",
            "quietcomfort",
            "airpods max",
            "momentum",
            "arctis",
            "beats studio",
            "beats solo",
        ];
        if HEADPHONE_HINTS.iter().any(|h| lower_name.contains(h)) {
            return Self::Headphones;
        }

        if let Some(raw_icon) = icon {
            let ic = raw_icon.trim().to_ascii_lowercase();
            let ic = ic.strip_suffix("-symbolic").unwrap_or(&ic);
            match ic {
                "audio-headphones" | "audio-headset" => return Self::Headphones,
                "input-gaming" => return Self::Controller,
                "input-mouse" | "input-touchpad" => return Self::Mouse,
                "input-keyboard" => return Self::Keyboard,
                "audio-card" | "audio-speakers" | "multimedia-player" => return Self::Speaker,
                _ => {}
            }
        }

        Self::Generic
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub mac: String,
    pub name: String,
    pub kind: BluetoothDeviceKind,
    pub battery: Option<u8>,
    pub charging: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BluetoothStatus {
    pub powered: bool,
    pub connected: bool,
    pub detail: String,
    pub devices: Vec<BluetoothDevice>,
}

impl BluetoothStatus {
    pub fn primary(&self) -> Option<&BluetoothDevice> {
        self.devices.first()
    }
}

impl Default for BluetoothStatus {
    fn default() -> Self {
        Self {
            powered: false,
            connected: false,
            detail: String::from("Off"),
            devices: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryKind {
    Discharging,
    Charging,
    Full,
    NotCharging,
    NoBattery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatteryStatus {
    pub present: bool,
    pub percent: u8,
    pub kind: BatteryKind,
    pub detail: String,
    pub eta: Option<String>,
}

impl Default for BatteryStatus {
    fn default() -> Self {
        Self {
            present: false,
            percent: 100,
            kind: BatteryKind::NoBattery,
            detail: String::from("AC Power"),
            eta: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationStatus {
    pub janodi_running: bool,
    pub count: usize,
    pub latest: String,
}

impl Default for NotificationStatus {
    fn default() -> Self {
        Self {
            janodi_running: false,
            count: 0,
            latest: String::from("No alerts"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanSpeed {
    /// Tachometer speed in RPM plus normalized load percentage (`0..=100`) for the meter bar.
    Rpm { rpm: u32, load_percent: u8 },
    /// Duty-cycle or cooling-state percentage (`0..=100`) when no RPM tachometer is available.
    Percent(u8),
}

impl FanSpeed {
    /// Soft reference ceiling used for the meter bar when the kernel does not expose `fan*_max`.
    const FALLBACK_MAX_RPM: u32 = 6000;

    pub fn from_rpm(rpm: u32, max_rpm: Option<u32>) -> Self {
        let load_percent = if rpm == 0 {
            0
        } else {
            let ceil = max_rpm
                .filter(|&m| (1_000..=25_000).contains(&m) && m >= rpm)
                .unwrap_or(Self::FALLBACK_MAX_RPM);
            ((u64::from(rpm) * 100 + u64::from(ceil) / 2) / u64::from(ceil)).min(100) as u8
        };
        Self::Rpm { rpm, load_percent }
    }

    pub fn load_percent(self) -> u8 {
        match self {
            Self::Rpm { load_percent, .. } => load_percent,
            Self::Percent(pct) => pct.min(100),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    /// Aggregate CPU utilization percentage (`0..=100`), or `None` before two `/proc/stat` samples exist.
    pub cpu_percent: Option<u8>,
    /// Memory utilization percentage (`0..=100`) from `/proc/meminfo`.
    pub ram_percent: Option<u8>,
    /// Root filesystem (`/`) utilization percentage (`0..=100`) from `statvfs`.
    pub storage_percent: Option<u8>,
    /// CPU package/die temperature in °C from `hwmon` / `thermal_zone`.
    pub cpu_temp_c: Option<u8>,
    /// Primary GPU utilization percentage (`0..=100`), preferring a discrete GPU over an integrated GPU.
    pub gpu_percent: Option<u8>,
    /// Primary PC fan speed (RPM from `hwmon`/ACPI, or % duty fallback when no tachometer exists).
    pub fan_speed: Option<FanSpeed>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerProfileStatus {
    pub available: bool,
    pub active: Option<PowerProfile>,
    pub profiles: Vec<PowerProfile>,
}

impl Default for PowerProfileStatus {
    fn default() -> Self {
        Self {
            available: false,
            active: None,
            profiles: PowerProfile::ALL.to_vec(),
        }
    }
}

impl PowerProfileStatus {
    pub fn active_index(&self) -> Option<usize> {
        let active = self.active?;
        self.profiles.iter().position(|&p| p == active)
    }

    pub fn apply_active(&mut self, profile: PowerProfile) {
        self.available = true;
        self.active = Some(profile);
        if !self.profiles.contains(&profile) {
            self.profiles.push(profile);
            self.profiles = canonicalize_power_profiles(&self.profiles);
        }
    }
}

fn canonicalize_power_profiles(raw: &[PowerProfile]) -> Vec<PowerProfile> {
    let mut out = Vec::with_capacity(PowerProfile::ALL.len());
    for candidate in PowerProfile::ALL {
        if raw.contains(&candidate) {
            out.push(candidate);
        }
    }
    if out.is_empty() {
        PowerProfile::ALL.to_vec()
    } else {
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemSnapshot {
    pub wifi: WifiStatus,
    pub bluetooth: BluetoothStatus,
    pub battery: BatteryStatus,
    pub power_profile: PowerProfileStatus,
    pub resources: ResourceUsage,
    pub notifications: NotificationStatus,
}

impl SystemSnapshot {
    pub fn demo() -> Self {
        Self {
            wifi: WifiStatus {
                enabled: true,
                connected: true,
                wired: false,
                label: String::from("Wi-Fi"),
                detail: String::from("Home-5G · 5 GHz"),
            },
            bluetooth: BluetoothStatus {
                powered: true,
                connected: true,
                detail: String::from("Earbuds · 82%"),
                devices: vec![BluetoothDevice {
                    mac: String::from("00:11:22:33:44:55"),
                    name: String::from("Earbuds"),
                    kind: BluetoothDeviceKind::Headphones,
                    battery: Some(82),
                    charging: false,
                }],
            },
            battery: BatteryStatus {
                present: true,
                percent: 78,
                kind: BatteryKind::Discharging,
                detail: String::from("4h 20m left"),
                eta: Some(String::from("4h 20m")),
            },
            power_profile: PowerProfileStatus {
                available: true,
                active: Some(PowerProfile::Balanced),
                profiles: PowerProfile::ALL.to_vec(),
            },
            resources: ResourceUsage {
                cpu_percent: Some(24),
                ram_percent: Some(61),
                storage_percent: Some(54),
                cpu_temp_c: Some(54),
                gpu_percent: Some(18),
                fan_speed: Some(FanSpeed::from_rpm(2400, None)),
            },
            notifications: NotificationStatus {
                janodi_running: true,
                count: 3,
                latest: String::from("Alex · Messages"),
            },
        }
    }

    pub fn set_demo_power_profile(&mut self, profile: PowerProfile) {
        self.power_profile.apply_active(profile);
    }

    pub fn toggle_demo_radio(&mut self, radio: Radio) {
        match radio {
            Radio::Wifi => {
                self.wifi = if self.wifi.enabled {
                    WifiStatus {
                        enabled: false,
                        detail: String::from("Off"),
                        ..WifiStatus::default()
                    }
                } else {
                    Self::demo().wifi
                };
            }
            Radio::Bluetooth => {
                self.bluetooth = if self.bluetooth.powered {
                    BluetoothStatus::default()
                } else {
                    Self::demo().bluetooth
                };
            }
        }
    }
}

pub fn poll_battery_wifi_bt() -> (BatteryStatus, WifiStatus, BluetoothStatus, PowerProfileStatus) {
    (
        read_battery(),
        read_wifi(),
        read_bluetooth(),
        read_power_profile(),
    )
}

const PP_DBUS_ENDPOINTS: [(&str, &str); 2] = [
    (
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
    ),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
];

/// Instant, zero-subprocess power profile probe from ACPI sysfs for startup.
pub fn read_initial_power_profile() -> PowerProfileStatus {
    read_power_profile_sysfs().unwrap_or_default()
}

/// Read active and available power profiles via `power-profiles-daemon` D-Bus,
/// falling back to ACPI `platform_profile`, `powerprofilesctl`, or `asusctl`.
pub fn read_power_profile() -> PowerProfileStatus {
    if let Some(status) = read_power_profile_dbus() {
        return status;
    }
    if let Some(status) = read_power_profile_sysfs() {
        return status;
    }
    if let Some(status) = read_power_profile_powerprofilesctl() {
        return status;
    }
    if let Some(status) = read_power_profile_asusctl() {
        return status;
    }
    PowerProfileStatus::default()
}

/// Switch the system power profile via `power-profiles-daemon` D-Bus, falling back
/// to `powerprofilesctl set` and `asusctl profile set`.
pub fn set_power_profile(profile: PowerProfile) -> Result<(), String> {
    if set_power_profile_dbus(profile) {
        return Ok(());
    }
    if run_stdout("powerprofilesctl", &["set", profile.dbus_name()]).is_some() {
        return Ok(());
    }
    if run_stdout("asusctl", &["profile", "set", profile.asus_name()]).is_some() {
        return Ok(());
    }
    Err(format!("Could not set {} mode", profile.label()))
}

fn power_profile_set_variant(iface: &str, profile: PowerProfile) -> Variant {
    (iface, "ActiveProfile", profile.dbus_name().to_variant()).to_variant()
}

fn set_power_profile_dbus(profile: PowerProfile) -> bool {
    let Ok(conn) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return false;
    };
    for (bus, path) in PP_DBUS_ENDPOINTS {
        let params = power_profile_set_variant(bus, profile);
        let res = conn.call_sync(
            Some(bus),
            path,
            "org.freedesktop.DBus.Properties",
            "Set",
            Some(&params),
            None,
            DBusCallFlags::NONE,
            1_000,
            gio::Cancellable::NONE,
        );
        if res.is_ok() {
            return true;
        }
    }
    false
}

fn read_power_profile_dbus() -> Option<PowerProfileStatus> {
    let conn = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()?;
    for (bus, path) in PP_DBUS_ENDPOINTS {
        let Ok(reply) = conn.call_sync(
            Some(bus),
            path,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&(bus,).to_variant()),
            None,
            DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        ) else {
            continue;
        };
        if reply.n_children() < 1 {
            continue;
        }
        let dict = reply.child_value(0);
        let mut active: Option<PowerProfile> = None;
        let mut profiles: Vec<PowerProfile> = Vec::new();
        for i in 0..dict.n_children() {
            let kv = dict.child_value(i);
            if kv.n_children() != 2 {
                continue;
            }
            let k_var = kv.child_value(0);
            let Some(key) = k_var.str() else {
                continue;
            };
            let val = kv
                .child_value(1)
                .get::<Variant>()
                .unwrap_or_else(|| kv.child_value(1));
            match key {
                "ActiveProfile" => {
                    active = val.str().and_then(PowerProfile::parse);
                }
                "Profiles" => {
                    for p_idx in 0..val.n_children() {
                        let p_dict = val.child_value(p_idx);
                        for f_idx in 0..p_dict.n_children() {
                            let f_kv = p_dict.child_value(f_idx);
                            if f_kv.n_children() != 2 {
                                continue;
                            }
                            if f_kv.child_value(0).str() == Some("Profile") {
                                let p_val = f_kv
                                    .child_value(1)
                                    .get::<Variant>()
                                    .unwrap_or_else(|| f_kv.child_value(1));
                                if let Some(prof) = p_val.str().and_then(PowerProfile::parse) {
                                    profiles.push(prof);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if active.is_some() || !profiles.is_empty() {
            if let Some(act) = active
                && !profiles.contains(&act)
            {
                profiles.push(act);
            }
            return Some(PowerProfileStatus {
                available: true,
                active,
                profiles: canonicalize_power_profiles(&profiles),
            });
        }
    }
    None
}

fn read_power_profile_sysfs() -> Option<PowerProfileStatus> {
    let active = read_trimmed(std::path::Path::new("/sys/firmware/acpi/platform_profile"))
        .as_deref()
        .and_then(PowerProfile::parse);
    let choices_raw = read_trimmed(std::path::Path::new(
        "/sys/firmware/acpi/platform_profile_choices",
    ));
    let mut profiles: Vec<PowerProfile> = choices_raw
        .as_deref()
        .map(parse_platform_profile_choices)
        .unwrap_or_default();
    if active.is_none() && profiles.is_empty() {
        return None;
    }
    if let Some(act) = active
        && !profiles.contains(&act)
    {
        profiles.push(act);
    }
    Some(PowerProfileStatus {
        available: true,
        active,
        profiles: canonicalize_power_profiles(&profiles),
    })
}

fn parse_platform_profile_choices(raw: &str) -> Vec<PowerProfile> {
    let parsed: Vec<PowerProfile> = raw
        .split_whitespace()
        .filter_map(PowerProfile::parse)
        .collect();
    if parsed.is_empty() {
        Vec::new()
    } else {
        canonicalize_power_profiles(&parsed)
    }
}

fn read_power_profile_powerprofilesctl() -> Option<PowerProfileStatus> {
    if let Some(list_raw) = run_stdout("powerprofilesctl", &["list"])
        && let Some(status) = parse_powerprofilesctl_list(&list_raw)
    {
        return Some(status);
    }
    let active = run_stdout("powerprofilesctl", &["get"])
        .as_deref()
        .and_then(PowerProfile::parse)?;
    Some(PowerProfileStatus {
        available: true,
        active: Some(active),
        profiles: PowerProfile::ALL.to_vec(),
    })
}

fn parse_powerprofilesctl_list(raw: &str) -> Option<PowerProfileStatus> {
    let mut active = None;
    let mut profiles = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(without_colon) = trimmed.strip_suffix(':') else {
            continue;
        };
        let (is_active, name) = match without_colon.strip_prefix('*') {
            Some(rest) => (true, rest.trim()),
            None => (false, without_colon.trim()),
        };
        if let Some(prof) = PowerProfile::parse(name) {
            if is_active {
                active = Some(prof);
            }
            profiles.push(prof);
        }
    }
    if active.is_none() && profiles.is_empty() {
        return None;
    }
    Some(PowerProfileStatus {
        available: true,
        active,
        profiles: canonicalize_power_profiles(&profiles),
    })
}

fn read_power_profile_asusctl() -> Option<PowerProfileStatus> {
    let active = run_stdout("asusctl", &["profile", "get"])
        .as_deref()
        .and_then(parse_asusctl_profile_get);
    let mut profiles = run_stdout("asusctl", &["profile", "list"])
        .as_deref()
        .map(parse_platform_profile_choices)
        .unwrap_or_default();
    if active.is_none() && profiles.is_empty() {
        return None;
    }
    if let Some(act) = active
        && !profiles.contains(&act)
    {
        profiles.push(act);
    }
    Some(PowerProfileStatus {
        available: true,
        active,
        profiles: canonicalize_power_profiles(&profiles),
    })
}

fn parse_asusctl_profile_get(raw: &str) -> Option<PowerProfile> {
    raw.split(|c: char| c.is_whitespace() || c == ':' || c == '.')
        .filter(|tok| !tok.is_empty())
        .filter_map(PowerProfile::parse)
        .last()
}

/// Instant, zero-subprocess initial snapshot for startup (RAM, root storage, CPU temp, sysfs fan,
/// and zero-cost sysfs GPU are immediate; CPU and NVML/fdinfo GPU fill in on the first poller tick).
pub fn read_initial_resources() -> ResourceUsage {
    let gpus = discover_gpus();
    ResourceUsage {
        cpu_percent: None,
        ram_percent: read_ram_percent(),
        storage_percent: read_storage_percent(),
        cpu_temp_c: read_cpu_temp_celsius(),
        gpu_percent: read_gpu_percent_fast_sysfs(&gpus),
        fan_speed: read_system_fan_speed(),
    }
}

/// Cumulative CPU jiffies snapshot from the aggregate `cpu ` line of `/proc/stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuSample {
    pub total: u64,
    pub idle: u64,
}

impl CpuSample {
    pub fn usage_percent(self, prev: Self) -> Option<u8> {
        let d_total = self.total.saturating_sub(prev.total);
        if d_total == 0 {
            return None;
        }
        let d_idle = self.idle.saturating_sub(prev.idle).min(d_total);
        let busy = d_total - d_idle;
        let pct = busy
            .saturating_mul(100)
            .saturating_add(d_total / 2)
            / d_total;
        Some(pct.min(100) as u8)
    }
}

/// Stateful, low-overhead sampler for CPU (`/proc/stat`), RAM (`/proc/meminfo`), root storage
/// (`statvfs("/")`), CPU temperature (`hwmon`/`thermal_zone`), GPU usage (dGPU preferred, iGPU
/// fallback), and PC fan speed (`hwmon`/ACPI/PWM/cooling_device).
pub struct ResourceSampler {
    prev_cpu: Option<(CpuSample, Instant)>,
    last_storage: Option<(Option<u8>, Instant)>,
    cached_gpus: Option<(Vec<GpuDevice>, Instant)>,
    prev_gpu_fdinfo: Option<FdinfoSnapshot>,
    last_usage: ResourceUsage,
}

/// If the previous delta sample is older than this (e.g. the panel was collapsed),
/// reset the baseline and request a brief follow-up sample instead of reporting a stale average.
const CPU_BASELINE_MAX_AGE: Duration = Duration::from_secs(12);
const GPU_FDINFO_MIN_DT: Duration = Duration::from_millis(50);

impl ResourceSampler {
    pub fn new(now: Instant) -> Self {
        let cpu = read_cpu_sample().map(|sample| (sample, now));
        let ram_percent = read_ram_percent();
        let storage_percent = read_storage_percent();
        let cpu_temp_c = read_cpu_temp_celsius();
        let gpus = discover_gpus();
        let gpu_percent = read_gpu_percent_fast_sysfs(&gpus);
        let fan_speed = read_system_fan_speed();
        Self {
            prev_cpu: cpu,
            last_storage: Some((storage_percent, now)),
            cached_gpus: Some((gpus, now)),
            prev_gpu_fdinfo: None,
            last_usage: ResourceUsage {
                cpu_percent: None,
                ram_percent,
                storage_percent,
                cpu_temp_c,
                gpu_percent,
                fan_speed,
            },
        }
    }

    /// Sample RAM (always), CPU temp (always), storage (when `storage_ttl` has expired), CPU delta,
    /// and — when `include_expanded` is `true` — GPU utilization and PC fan speed.
    /// Skipping GPU/fan polling while collapsed avoids waking RTD3-suspended dGPUs or walking
    /// `/proc` fdinfo when the telemetry strip is not visible.
    ///
    /// Returns `(usage, needs_warmup)` where `needs_warmup` is `true` when CPU or `fdinfo` GPU
    /// needed a fresh baseline and a short follow-up sample should be scheduled.
    pub fn sample(
        &mut self,
        now: Instant,
        storage_ttl: Duration,
        include_expanded: bool,
    ) -> (ResourceUsage, bool) {
        let ram_percent = read_ram_percent().or(self.last_usage.ram_percent);
        let cpu_temp_c = read_cpu_temp_celsius().or(self.last_usage.cpu_temp_c);
        let storage_percent = match self.last_storage {
            Some((cached, ts)) if now.saturating_duration_since(ts) < storage_ttl => cached,
            _ => {
                let fresh = read_storage_percent().or(self.last_usage.storage_percent);
                self.last_storage = Some((fresh, now));
                fresh
            }
        };

        let mut needs_warmup = false;
        let cpu_percent = match read_cpu_sample() {
            Some(cur) => match self.prev_cpu {
                Some((prev, ts)) if now.saturating_duration_since(ts) <= CPU_BASELINE_MAX_AGE => {
                    match cur.usage_percent(prev) {
                        Some(pct) => {
                            self.prev_cpu = Some((cur, now));
                            Some(pct)
                        }
                        None => {
                            // Too little time elapsed since baseline; keep baseline and warm up.
                            needs_warmup = true;
                            self.last_usage.cpu_percent
                        }
                    }
                }
                _ => {
                    self.prev_cpu = Some((cur, now));
                    needs_warmup = true;
                    self.last_usage.cpu_percent
                }
            },
            None => self.last_usage.cpu_percent,
        };

        let (gpu_percent, fan_speed) = if include_expanded {
            let sys_fan = read_system_fan_speed();
            let gpus = self.gpus_refreshed(now, storage_ttl);
            let (gpu_pct, nvml_fan, gpu_needs_warmup) =
                sample_gpu_usage(&gpus, now, &mut self.prev_gpu_fdinfo, sys_fan.is_none());
            if gpu_needs_warmup {
                needs_warmup = true;
            }
            let gpu_final = gpu_pct
                .or_else(|| gpu_needs_warmup.then_some(self.last_usage.gpu_percent).flatten());
            let fan_final = sys_fan.or(nvml_fan);
            (gpu_final, fan_final)
        } else {
            (self.last_usage.gpu_percent, self.last_usage.fan_speed)
        };

        let usage = ResourceUsage {
            cpu_percent,
            ram_percent,
            storage_percent,
            cpu_temp_c,
            gpu_percent,
            fan_speed,
        };
        self.last_usage = usage;
        (usage, needs_warmup)
    }

    /// Lightweight delta sample used after a brief warmup delay on panel expand (refreshes CPU
    /// and, when using `drm-fdinfo`, GPU utilization).
    pub fn sample_warmup(&mut self, now: Instant) -> ResourceUsage {
        if let Some(cur) = read_cpu_sample() {
            if let Some((prev, _)) = self.prev_cpu {
                if let Some(pct) = cur.usage_percent(prev) {
                    self.prev_cpu = Some((cur, now));
                    self.last_usage.cpu_percent = Some(pct);
                }
            } else {
                self.prev_cpu = Some((cur, now));
            }
        }
        if self.prev_gpu_fdinfo.is_some() {
            let gpus = self
                .cached_gpus
                .as_ref()
                .map(|(list, _)| list.clone())
                .unwrap_or_default();
            let (gpu_pct, _, _) =
                sample_gpu_usage(&gpus, now, &mut self.prev_gpu_fdinfo, false);
            if let Some(pct) = gpu_pct {
                self.last_usage.gpu_percent = Some(pct);
            }
        }
        self.last_usage
    }

    fn gpus_refreshed(&mut self, now: Instant, ttl: Duration) -> Vec<GpuDevice> {
        match &self.cached_gpus {
            Some((list, ts)) if now.saturating_duration_since(*ts) < ttl => list.clone(),
            _ => {
                let fresh = discover_gpus();
                self.cached_gpus = Some((fresh.clone(), now));
                fresh
            }
        }
    }
}

fn read_head_bytes<const N: usize>(path: &str) -> Option<([u8; N], usize)> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; N];
    let mut len = 0;
    while len < N {
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some((buf, len))
}

pub fn read_cpu_sample() -> Option<CpuSample> {
    let (buf, len) = read_head_bytes::<256>("/proc/stat")?;
    let raw = std::str::from_utf8(&buf[..len]).ok()?;
    parse_proc_stat_cpu(raw)
}

fn parse_proc_stat_cpu(raw: &str) -> Option<CpuSample> {
    let line = raw.lines().next()?;
    let rest = line.strip_prefix("cpu ")?;
    let mut cols = [0u64; 8];
    let mut count = 0usize;
    for token in rest.split_whitespace().take(8) {
        cols[count] = token.parse::<u64>().ok()?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let idle = cols[3].saturating_add(if count >= 5 { cols[4] } else { 0 });
    let total = cols[..count]
        .iter()
        .copied()
        .fold(0u64, u64::saturating_add);
    Some(CpuSample { total, idle })
}

pub fn read_ram_percent() -> Option<u8> {
    let (buf, len) = read_head_bytes::<512>("/proc/meminfo")?;
    let raw = std::str::from_utf8(&buf[..len]).ok()?;
    parse_proc_meminfo_percent(raw)
}

fn parse_proc_meminfo_percent(raw: &str) -> Option<u8> {
    let mut total: Option<u64> = None;
    let mut available: Option<u64> = None;
    let mut free: Option<u64> = None;
    let mut buffers: Option<u64> = None;
    let mut cached: Option<u64> = None;

    for line in raw.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = || {
            rest.split_whitespace()
                .next()
                .and_then(|tok| tok.parse::<u64>().ok())
        };
        match key {
            "MemTotal" => total = value(),
            "MemAvailable" => available = value(),
            "MemFree" => free = value(),
            "Buffers" => buffers = value(),
            "Cached" => cached = value(),
            _ => {}
        }
        if total.is_some() && available.is_some() {
            break;
        }
    }

    let total = total.filter(|&t| t > 0)?;
    let avail = available.or_else(|| {
        Some(
            free?
                .saturating_add(buffers.unwrap_or(0))
                .saturating_add(cached.unwrap_or(0)),
        )
    })?;
    let used = total.saturating_sub(avail);
    let pct = used
        .saturating_mul(100)
        .saturating_add(total / 2)
        / total;
    Some(pct.min(100) as u8)
}

pub fn read_storage_percent() -> Option<u8> {
    // SAFETY: Zeroed `statvfs` is a valid initial representation before passing to libc::statvfs with NUL-terminated `"/"`.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `"/"` is NUL-terminated and `stat` points to valid writable stack memory.
    let rc = unsafe { libc::statvfs(c"/".as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    compute_storage_percent(
        u64::from(stat.f_blocks),
        u64::from(stat.f_bfree),
        u64::from(stat.f_bavail),
    )
}

pub fn read_cpu_temp_celsius() -> Option<u8> {
    if let Some(c) = read_hwmon_cpu_temp() {
        return Some(c);
    }
    read_thermal_zone_cpu_temp()
}

fn parse_millidegrees_c(raw: &str) -> Option<u8> {
    let milli = raw.trim().parse::<i64>().ok()?;
    let c = (milli + 500) / 1000;
    (5..=125).contains(&c).then_some(c as u8)
}

fn classify_hwmon_cpu_driver(name_lower: &str) -> Option<(usize, bool)> {
    // Dedicated CPU / SoC thermal drivers (may use unlabeled fallback sensors).
    const DEDICATED: [&str; 12] = [
        "k10temp",
        "zenpower",
        "zenpower3",
        "coretemp",
        "cpu_thermal",
        "x86_pkg_temp",
        "soc_thermal",
        "bcm2835_thermal",
        "scpi_sensors",
        "scmi_sensors",
        "armada_thermal",
        "qcom_tsens",
    ];
    if let Some(idx) = DEDICATED.iter().position(|&drv| drv == name_lower) {
        return Some((idx, false));
    }

    // Laptop EC / platform thermal drivers (prefer labeled CPU sensors; allow fallback if none labeled).
    const PLATFORM: [&str; 16] = [
        "thinkpad",
        "dell_smm",
        "dell_ddv",
        "asus-ec-sensors",
        "asus_ec_sensors",
        "applesmc",
        "macsmc_hwmon",
        "macsmc-hwmon",
        "cros_ec",
        "hp",
        "acer",
        "lenovo",
        "legion_hwmon",
        "msi_ec",
        "system76",
        "tuxedo",
    ];
    if let Some(idx) = PLATFORM.iter().position(|&drv| drv == name_lower) {
        return Some((DEDICATED.len() + idx, false));
    }

    // Generic motherboard Super I/O chips (Nuvoton, ITE, Fintek, Winbond): require explicit CPU label
    // so unconnected/VRM/ambient thermistors are never mistaken for CPU temperature.
    if name_lower.starts_with("nct")
        || name_lower.starts_with("it8")
        || name_lower.starts_with("f71")
        || name_lower.starts_with("w83")
        || name_lower.starts_with("gigabyte")
    {
        return Some((DEDICATED.len() + PLATFORM.len(), true));
    }

    None
}

fn cpu_temp_label_rank(label_lower: &str) -> Option<u8> {
    if label_lower.contains("tdie") {
        Some(0)
    } else if label_lower.contains("tctl")
        || label_lower.contains("package")
        || label_lower == "cpu"
        || label_lower.contains("cpu die")
        || label_lower.contains("cpu package")
    {
        Some(1)
    } else if label_lower.contains("cputin")
        || label_lower.contains("peci")
        || label_lower.contains("cpu")
        || label_lower.contains("soc")
    {
        Some(2)
    } else if label_lower.starts_with("core") {
        Some(3)
    } else {
        None
    }
}

fn read_hwmon_cpu_temp() -> Option<u8> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut best: Option<(usize, u8)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = read_trimmed(&dir.join("name")) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let Some((rank, require_cpu_label)) = classify_hwmon_cpu_driver(&lower) else {
            continue;
        };
        let Some(temp) = pick_hwmon_temp(&dir, require_cpu_label) else {
            continue;
        };
        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, temp));
            if rank == 0 {
                break;
            }
        }
    }
    best.map(|(_, temp)| temp)
}

fn pick_hwmon_temp(dir: &Path, require_cpu_label: bool) -> Option<u8> {
    let entries = fs::read_dir(dir).ok()?;
    let mut indices: Vec<u32> = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else {
            continue;
        };
        if let Some(num) = s
            .strip_prefix("temp")
            .and_then(|rest| rest.strip_suffix("_input"))
            && let Ok(idx) = num.parse::<u32>()
        {
            indices.push(idx);
        }
    }
    indices.sort_unstable();

    let mut best_labeled: Option<(u8, u8)> = None;
    let mut max_core: Option<u8> = None;
    let mut fallback: Option<u8> = None;

    for idx in indices {
        let input = dir.join(format!("temp{idx}_input"));
        let Some(raw) = read_trimmed(&input) else {
            continue;
        };
        let Some(temp) = parse_millidegrees_c(&raw) else {
            continue;
        };
        if fallback.is_none() {
            fallback = Some(temp);
        }
        if let Some(label) = read_trimmed(&dir.join(format!("temp{idx}_label"))) {
            let lower = label.to_ascii_lowercase();
            if let Some(rank) = cpu_temp_label_rank(&lower) {
                if rank == 3 {
                    max_core = Some(max_core.map_or(temp, |cur| cur.max(temp)));
                } else if best_labeled.is_none_or(|(best_rank, _)| rank < best_rank) {
                    best_labeled = Some((rank, temp));
                }
            }
        }
    }

    best_labeled
        .map(|(_, t)| t)
        .or(max_core)
        .or_else(|| (!require_cpu_label).then_some(fallback).flatten())
}

fn classify_thermal_zone_rank(type_lower: &str) -> Option<u8> {
    if type_lower.contains("iwlwifi")
        || type_lower.contains("wifi")
        || type_lower.contains("wlan")
        || type_lower.contains("nvme")
        || type_lower.contains("ssd")
        || type_lower.contains("bat")
        || type_lower.contains("gpu")
        || type_lower.contains("pch")
        || type_lower.contains("ddr")
        || type_lower.contains("dimm")
        || type_lower.contains("int3400")
        || type_lower.contains("charger")
        || type_lower.contains("usb")
        || type_lower.contains("skin")
        || type_lower.contains("ambient")
    {
        return None;
    }
    if type_lower.contains("x86_pkg_temp")
        || type_lower.contains("k10temp")
        || type_lower.contains("cpu")
        || type_lower.contains("tcpu")
        || type_lower.contains("b0d4")
        || type_lower.contains("soc")
        || type_lower.contains("pkg")
    {
        Some(0)
    } else if type_lower.contains("acpitz") {
        Some(1)
    } else {
        Some(2)
    }
}

fn read_thermal_zone_cpu_temp() -> Option<u8> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut best: Option<(u8, u8)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("thermal_zone") {
            continue;
        }
        let kind = read_trimmed(&dir.join("type")).unwrap_or_default();
        let Some(rank) = classify_thermal_zone_rank(&kind.to_ascii_lowercase()) else {
            continue;
        };
        let Some(temp) = read_trimmed(&dir.join("temp")).and_then(|s| parse_millidegrees_c(&s))
        else {
            continue;
        };
        if best.is_none_or(|(best_rank, _)| rank < best_rank) {
            best = Some((rank, temp));
        }
    }
    best.map(|(_, temp)| temp)
}

// =========================================================================
// Universal GPU discovery & utilization (dGPU preferred, iGPU fallback)
// =========================================================================

const PCI_VENDOR_AMD: u16 = 0x1002;
const PCI_VENDOR_AMD_SOC: u16 = 0x1022;
const PCI_VENDOR_NVIDIA: u16 = 0x10de;
const PCI_VENDOR_INTEL: u16 = 0x8086;

#[derive(Clone, Debug, PartialEq, Eq)]
struct GpuDevice {
    pci_slot: Option<String>,
    sysfs_dev: PathBuf,
    driver: String,
    vendor: Option<u16>,
    is_discrete: bool,
    is_virtual: bool,
    boot_vga: bool,
}

impl GpuDevice {
    fn is_runtime_suspended(&self) -> bool {
        read_trimmed(&self.sysfs_dev.join("power/runtime_status")).as_deref() == Some("suspended")
    }

    fn is_nvidia_proprietary(&self) -> bool {
        self.driver == "nvidia"
            || (self.vendor == Some(PCI_VENDOR_NVIDIA) && self.driver != "nouveau")
    }

    fn fdinfo_target_key(&self) -> String {
        if let Some(slot) = &self.pci_slot {
            format!("pci:{slot}")
        } else {
            format!("drv:{}", self.driver)
        }
    }
}

fn parse_hex_u32(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u32::from_str_radix(hex, 16).ok()
}

fn looks_like_pci_slot(name: &str) -> bool {
    let mut parts = name.split(':');
    let (Some(dom), Some(bus), Some(dev_fn), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Some((dev, func)) = dev_fn.split_once('.') else {
        return false;
    };
    dom.len() >= 4
        && bus.len() == 2
        && dev.len() == 2
        && func.len() == 1
        && dom.bytes().all(|b| b.is_ascii_hexdigit())
        && bus.bytes().all(|b| b.is_ascii_hexdigit())
        && dev.bytes().all(|b| b.is_ascii_hexdigit())
        && func.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_pci_root_bus(pci_slot: Option<&str>) -> bool {
    let Some(slot) = pci_slot else {
        return false;
    };
    slot.split(':')
        .nth(1)
        .is_some_and(|bus| bus.eq_ignore_ascii_case("00"))
}

fn has_amd_soc_sibling_pci(pci_slot: &str) -> bool {
    let Some((prefix, _)) = pci_slot.rsplit_once('.') else {
        return false;
    };
    let prefix_dot = format!("{prefix}.");
    let Ok(entries) = fs::read_dir("/sys/bus/pci/devices") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix_dot) || name_str.eq_ignore_ascii_case(pci_slot) {
            continue;
        }
        if read_trimmed(&entry.path().join("vendor"))
            .as_deref()
            .and_then(parse_hex_u32)
            .is_some_and(|v| v == u32::from(PCI_VENDOR_AMD_SOC))
        {
            return true;
        }
    }
    false
}

fn classify_gpu_is_discrete(
    gpu_type_sysfs: Option<&str>,
    apu_sysfs: Option<&str>,
    vendor: Option<u16>,
    pci_class: Option<u32>,
    pci_slot: Option<&str>,
    has_amd_soc_sibling: bool,
    has_pcie_bw: bool,
) -> bool {
    if let Some(gt) = gpu_type_sysfs {
        let lower = gt.trim().to_ascii_lowercase();
        if lower == "discrete" {
            return true;
        }
        if lower == "integrated" {
            return false;
        }
    }
    if let Some(apu) = apu_sysfs {
        match apu.trim() {
            "1" => return false,
            "0" => return true,
            _ => {}
        }
    }
    // Non-PCI platform / SoC GPUs (ARM, Apple Silicon, Raspberry Pi, etc.) are integrated.
    if pci_slot.is_none() && vendor.is_none() {
        return false;
    }
    // PCI class 0x0302xx (3D controller) is standard for MUXless/Optimus discrete GPUs.
    if pci_class.is_some_and(|c| (c & 0x00ff_ff00) == 0x0003_0200) {
        return true;
    }
    match vendor {
        Some(PCI_VENDOR_NVIDIA) => true,
        Some(PCI_VENDOR_INTEL) => !is_pci_root_bus(pci_slot),
        Some(PCI_VENDOR_AMD) => has_pcie_bw || !(is_pci_root_bus(pci_slot) || has_amd_soc_sibling),
        _ => !is_pci_root_bus(pci_slot),
    }
}

fn is_ignored_drm_driver(driver: &str) -> bool {
    matches!(
        driver,
        "" | "simpledrm"
            | "simple-framebuffer"
            | "efidrm"
            | "vkms"
            | "vgem"
            | "evdi"
            | "udl"
            | "gm12u320"
            | "vfio-pci"
            | "pci-stub"
            | "pciback"
    )
}

fn is_virtual_or_bmc_driver(driver: &str) -> bool {
    matches!(
        driver,
        "virtio-pci"
            | "virtio_gpu"
            | "vmwgfx"
            | "qxl"
            | "bochs"
            | "bochs-drm"
            | "cirrus"
            | "ast"
            | "mgag200"
            | "hyperv_drm"
            | "vboxvideo"
    )
}

fn build_gpu_device(dev_path: &Path, drm_card: Option<&Path>) -> Option<GpuDevice> {
    let driver = fs::read_link(dev_path.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    if is_ignored_drm_driver(&driver) {
        return None;
    }

    let canonical = fs::canonicalize(dev_path).unwrap_or_else(|_| dev_path.to_path_buf());
    let pci_slot = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| looks_like_pci_slot(n))
        .map(|s| s.to_ascii_lowercase());

    let vendor = read_trimmed(&canonical.join("vendor"))
        .as_deref()
        .and_then(parse_hex_u32)
        .and_then(|v| u16::try_from(v).ok());
    let pci_class = read_trimmed(&canonical.join("class"))
        .as_deref()
        .and_then(parse_hex_u32);
    let boot_vga = read_trimmed(&canonical.join("boot_vga")).as_deref() == Some("1");

    let gpu_type_sysfs = read_trimmed(&canonical.join("gpu_type"))
        .or_else(|| drm_card.and_then(|c| read_trimmed(&c.join("gpu_type"))));
    let apu_sysfs = read_trimmed(&canonical.join("apu"));
    let has_amd_soc_sibling = vendor == Some(PCI_VENDOR_AMD)
        && pci_slot.as_deref().is_some_and(has_amd_soc_sibling_pci);
    let has_pcie_bw = canonical.join("pcie_bw").exists();

    let is_discrete = classify_gpu_is_discrete(
        gpu_type_sysfs.as_deref(),
        apu_sysfs.as_deref(),
        vendor,
        pci_class,
        pci_slot.as_deref(),
        has_amd_soc_sibling,
        has_pcie_bw,
    );
    let is_virtual = is_virtual_or_bmc_driver(&driver);

    Some(GpuDevice {
        pci_slot,
        sysfs_dev: canonical,
        driver,
        vendor,
        is_discrete,
        is_virtual,
        boot_vga,
    })
}

fn sort_gpus_by_priority(gpus: &mut [GpuDevice]) {
    gpus.sort_by(|a, b| {
        (
            a.is_virtual,
            !a.is_discrete,
            a.is_runtime_suspended(),
            !a.boot_vga,
            a.pci_slot.as_deref().unwrap_or(""),
            a.driver.as_str(),
        )
            .cmp(&(
                b.is_virtual,
                !b.is_discrete,
                b.is_runtime_suspended(),
                !b.boot_vga,
                b.pci_slot.as_deref().unwrap_or(""),
                b.driver.as_str(),
            ))
    });
}

fn discover_gpus() -> Vec<GpuDevice> {
    let mut gpus: Vec<GpuDevice> = Vec::new();
    let mut seen_paths: Vec<PathBuf> = Vec::new();

    // 1. Scan /sys/class/drm/card<N> (covers PCI GPUs with DRM nodes + non-PCI ARM/SoC GPUs).
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            let Some(rest) = name.strip_prefix("card") else {
                continue;
            };
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let card_path = entry.path();
            let dev_link = card_path.join("device");
            if !dev_link.exists() {
                continue;
            }
            if let Some(gpu) = build_gpu_device(&dev_link, Some(&card_path))
                && !seen_paths.contains(&gpu.sysfs_dev)
            {
                seen_paths.push(gpu.sysfs_dev.clone());
                gpus.push(gpu);
            }
        }
    }

    // 2. Scan /sys/bus/pci/devices for display controllers (catches NVIDIA GPUs when nvidia_drm.modeset=0
    //    or headless compute GPUs without a DRM card node).
    if let Ok(entries) = fs::read_dir("/sys/bus/pci/devices") {
        for entry in entries.flatten() {
            let dev_path = entry.path();
            let Some(class) = read_trimmed(&dev_path.join("class"))
                .as_deref()
                .and_then(parse_hex_u32)
            else {
                continue;
            };
            // Base class 0x03 = Display controller (0x0300 VGA, 0x0302 3D controller, 0x0380 Display).
            if (class >> 16) != 0x03 {
                continue;
            }
            if let Some(gpu) = build_gpu_device(&dev_path, None)
                && !seen_paths.contains(&gpu.sysfs_dev)
            {
                seen_paths.push(gpu.sysfs_dev.clone());
                gpus.push(gpu);
            }
        }
    }

    sort_gpus_by_priority(&mut gpus);
    gpus
}

fn read_sysfs_gpu_busy(dev: &Path) -> Option<u8> {
    if let Some(pct) = read_u64(&dev.join("gpu_busy_percent")) {
        return Some(pct.min(100) as u8);
    }
    read_devfreq_gpu_load(dev)
}

fn read_devfreq_gpu_load(dev: &Path) -> Option<u8> {
    let entries = fs::read_dir(dev.join("devfreq")).ok()?;
    for entry in entries.flatten() {
        if let Some(raw) = read_trimmed(&entry.path().join("load"))
            && let Some(pct) = parse_devfreq_load(&raw)
        {
            return Some(pct);
        }
    }
    None
}

fn parse_devfreq_load(raw: &str) -> Option<u8> {
    let head = raw.trim().split('@').next()?.trim();
    let pct = head.parse::<u32>().ok()?;
    (pct <= 100).then_some(pct as u8)
}

/// Fast, zero-subprocess startup GPU check (handles `amdgpu` sysfs and suspended dGPUs without
/// calling NVML or scanning `/proc` fdinfo on the GTK main thread).
fn read_gpu_percent_fast_sysfs(gpus: &[GpuDevice]) -> Option<u8> {
    for gpu in gpus {
        if gpu.is_runtime_suspended() {
            return Some(0);
        }
        if let Some(pct) = read_sysfs_gpu_busy(&gpu.sysfs_dev) {
            return Some(pct);
        }
        // If the primary (highest-priority) GPU needs NVML or fdinfo, wait for the background
        // poller instead of showing a lower-priority iGPU briefly on startup.
        if gpu.is_nvidia_proprietary() || matches!(gpu.driver.as_str(), "i915" | "xe") {
            return None;
        }
    }
    None
}

fn sample_gpu_usage(
    gpus: &[GpuDevice],
    now: Instant,
    prev_fdinfo: &mut Option<FdinfoSnapshot>,
    want_nvml_fan_fallback: bool,
) -> (Option<u8>, Option<FanSpeed>, bool) {
    for gpu in gpus {
        if gpu.is_runtime_suspended() {
            return (Some(0), None, false);
        }

        if let Some(pct) = read_sysfs_gpu_busy(&gpu.sysfs_dev) {
            return (Some(pct), None, false);
        }

        if gpu.is_nvidia_proprietary() {
            if let Some((pct, fan)) =
                read_nvidia_gpu_usage(gpu.pci_slot.as_deref(), want_nvml_fan_fallback)
            {
                return (Some(pct), fan, false);
            }
            continue;
        }

        // Universal fallback for Intel (`i915`, `xe`) and ARM/SoC DRM drivers via `drm-fdinfo`.
        let target_key = gpu.fdinfo_target_key();
        let snap = read_drm_fdinfo_snapshot(now, gpu.pci_slot.as_deref(), &gpu.driver, &target_key);
        if snap.has_supported_counters() {
            let delta = prev_fdinfo.as_ref().and_then(|prev| {
                if prev.target_key == target_key {
                    compute_fdinfo_utilization(prev, &snap)
                } else {
                    None
                }
            });
            let needs_warmup = delta.is_none();
            let dt_ok = prev_fdinfo.as_ref().is_some_and(|prev| {
                prev.target_key == target_key
                    && now.saturating_duration_since(prev.at) >= GPU_FDINFO_MIN_DT
            });
            if delta.is_some() || !dt_ok || prev_fdinfo.as_ref().is_none_or(|p| p.target_key != target_key) {
                *prev_fdinfo = Some(snap);
            }
            return (delta, None, needs_warmup);
        }
    }
    (None, None, false)
}

// --- Direct NVML via `dlopen("libnvidia-ml.so.1")` with RAII shutdown & `nvidia-smi` fallback ---

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

struct NvmlLib {
    init: unsafe extern "C" fn() -> c_uint,
    shutdown: unsafe extern "C" fn() -> c_uint,
    handle_by_pci: Option<unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_uint>,
    handle_by_index: unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_uint,
    utilization_rates: unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_uint,
    fan_speed: Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint>,
}

struct NvmlSession<'a>(&'a NvmlLib);

impl Drop for NvmlSession<'_> {
    fn drop(&mut self) {
        // SAFETY: Always releases the NVML handle opened by `nvmlInit` so laptop dGPUs can return to D3cold.
        unsafe {
            (self.0.shutdown)();
        }
    }
}

fn load_nvml() -> Option<&'static NvmlLib> {
    static NVML: OnceLock<Option<NvmlLib>> = OnceLock::new();
    NVML.get_or_init(|| {
        const LIBS: [&CStr; 2] = [c"libnvidia-ml.so.1", c"libnvidia-ml.so"];
        let mut handle: *mut c_void = std::ptr::null_mut();
        for lib in LIBS {
            // SAFETY: NUL-terminated static library name; loaded handle is intentionally kept for process lifetime.
            let h = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
            if !h.is_null() {
                handle = h;
                break;
            }
        }
        if handle.is_null() {
            return None;
        }

        // SAFETY: `handle` is a valid `dlopen` handle; returned symbol addresses are checked non-null before transmute.
        unsafe {
            let sym = |name: &CStr| -> Option<*mut c_void> {
                let p = libc::dlsym(handle, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            let init_ptr = sym(c"nvmlInit_v2").or_else(|| sym(c"nvmlInit"))?;
            let shutdown_ptr = sym(c"nvmlShutdown")?;
            let by_pci_ptr = sym(c"nvmlDeviceGetHandleByPciBusId_v2")
                .or_else(|| sym(c"nvmlDeviceGetHandleByPciBusId"));
            let by_idx_ptr = sym(c"nvmlDeviceGetHandleByIndex_v2")
                .or_else(|| sym(c"nvmlDeviceGetHandleByIndex"))?;
            let util_ptr = sym(c"nvmlDeviceGetUtilizationRates")?;
            let fan_ptr = sym(c"nvmlDeviceGetFanSpeed");

            Some(NvmlLib {
                init: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> c_uint>(init_ptr),
                shutdown: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> c_uint>(
                    shutdown_ptr,
                ),
                handle_by_pci: by_pci_ptr.map(|p| {
                    std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_uint,
                    >(p)
                }),
                handle_by_index: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_uint,
                >(by_idx_ptr),
                utilization_rates: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_uint,
                >(util_ptr),
                fan_speed: fan_ptr.map(|p| {
                    std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_uint,
                    >(p)
                }),
            })
        }
    })
    .as_ref()
}

fn read_nvidia_gpu_usage(
    pci_slot: Option<&str>,
    want_fan_fallback: bool,
) -> Option<(u8, Option<FanSpeed>)> {
    if let Some(nvml) = load_nvml() {
        // SAFETY: NVML C ABI calls; `NvmlSession` guarantees `nvmlShutdown()` on every exit path.
        unsafe {
            if (nvml.init)() == 0 {
                let _session = NvmlSession(nvml);
                let mut dev: *mut c_void = std::ptr::null_mut();
                let mut got_dev = false;
                if let (Some(by_pci), Some(slot)) = (nvml.handle_by_pci, pci_slot)
                    && let Ok(c_slot) = CString::new(slot)
                    && by_pci(c_slot.as_ptr(), &mut dev) == 0
                    && !dev.is_null()
                {
                    got_dev = true;
                }
                if !got_dev && (nvml.handle_by_index)(0, &mut dev) == 0 && !dev.is_null() {
                    got_dev = true;
                }
                if got_dev {
                    let mut util = NvmlUtilization::default();
                    if (nvml.utilization_rates)(dev, &mut util) == 0 {
                        let fan = if want_fan_fallback {
                            nvml.fan_speed.and_then(|get_fan| {
                                let mut pct: c_uint = 0;
                                (get_fan(dev, &mut pct) == 0)
                                    .then(|| FanSpeed::Percent(pct.min(100) as u8))
                            })
                        } else {
                            None
                        };
                        return Some((util.gpu.min(100) as u8, fan));
                    }
                }
            }
        }
    }

    // Subprocess fallback (e.g. NixOS/wrapped environments where `libnvidia-ml.so.1` isn't on standard search path).
    let query = if want_fan_fallback {
        "--query-gpu=utilization.gpu,fan.speed"
    } else {
        "--query-gpu=utilization.gpu"
    };
    let raw = match pci_slot {
        Some(slot) => run_stdout(
            "nvidia-smi",
            &[query, "--format=csv,noheader,nounits", "-i", slot],
        )
        .or_else(|| run_stdout("nvidia-smi", &[query, "--format=csv,noheader,nounits"])),
        None => run_stdout("nvidia-smi", &[query, "--format=csv,noheader,nounits"]),
    }?;
    parse_nvidia_smi_csv(&raw, want_fan_fallback)
}

fn parse_nvidia_smi_csv(raw: &str, want_fan: bool) -> Option<(u8, Option<FanSpeed>)> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split(',');
    let gpu = parts.next()?.trim().parse::<u32>().ok()?.min(100) as u8;
    let fan = if want_fan {
        parts
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|p| FanSpeed::Percent(p.min(100) as u8))
    } else {
        None
    };
    Some((gpu, fan))
}

// --- Standard Linux `drm-fdinfo` engine accounting (Intel `i915`/`xe`, ARM/SoC GPUs) ---

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FdinfoClient {
    /// Engine cumulative execution time in nanoseconds (`drm-engine-<name>: <ns> ns`).
    engine_ns: HashMap<String, u64>,
    /// Cycle-based active and total counters (`drm-cycles-<name>` / `drm-total-cycles-<name>`, e.g. Intel `xe`).
    engine_cycles: HashMap<String, (u64, u64)>,
    /// Multi-instance engine capacity (`drm-engine-capacity-<name>`, defaults to 1).
    capacities: HashMap<String, u64>,
}

#[derive(Clone, Debug)]
struct FdinfoSnapshot {
    at: Instant,
    target_key: String,
    clients: HashMap<u64, FdinfoClient>,
}

impl FdinfoSnapshot {
    fn has_supported_counters(&self) -> bool {
        self.clients
            .values()
            .any(|c| !c.engine_ns.is_empty() || !c.engine_cycles.is_empty())
    }
}

struct ParsedFdinfo {
    driver: String,
    pdev: Option<String>,
    client_id: u64,
    client: FdinfoClient,
}

fn parse_drm_fdinfo(raw: &str) -> Option<ParsedFdinfo> {
    let mut driver: Option<String> = None;
    let mut pdev: Option<String> = None;
    let mut client_id: Option<u64> = None;
    let mut engine_ns: HashMap<String, u64> = HashMap::new();
    let mut active_cycles: HashMap<String, u64> = HashMap::new();
    let mut total_cycles: HashMap<String, u64> = HashMap::new();
    let mut capacities: HashMap<String, u64> = HashMap::new();

    for line in raw.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "drm-driver" => driver = Some(val.to_ascii_lowercase()),
            "drm-pdev" => pdev = Some(val.to_ascii_lowercase()),
            "drm-client-id" => client_id = val.parse::<u64>().ok(),
            _ => {
                if let Some(eng) = key.strip_prefix("drm-engine-capacity-") {
                    if let Ok(cap) = val.parse::<u64>()
                        && cap > 0
                    {
                        capacities.insert(eng.to_owned(), cap);
                    }
                } else if let Some(eng) = key.strip_prefix("drm-engine-") {
                    let mut tokens = val.split_whitespace();
                    if let (Some(num), Some("ns")) = (tokens.next(), tokens.next())
                        && let Ok(ns) = num.parse::<u64>()
                    {
                        engine_ns.insert(eng.to_owned(), ns);
                    }
                } else if let Some(eng) = key
                    .strip_prefix("drm-cycles-")
                    .or_else(|| key.strip_prefix("cycles-"))
                    && let Ok(c) = val.parse::<u64>()
                {
                    active_cycles.insert(eng.to_owned(), c);
                } else if let Some(eng) = key
                    .strip_prefix("drm-total-cycles-")
                    .or_else(|| key.strip_prefix("total-cycles-"))
                    && let Ok(c) = val.parse::<u64>()
                {
                    total_cycles.insert(eng.to_owned(), c);
                }
            }
        }
    }

    let driver = driver?;
    let client_id = client_id?;
    let mut engine_cycles = HashMap::new();
    for (eng, act) in active_cycles {
        if let Some(&tot) = total_cycles.get(&eng) {
            engine_cycles.insert(eng, (act, tot));
        }
    }

    Some(ParsedFdinfo {
        driver,
        pdev,
        client_id,
        client: FdinfoClient {
            engine_ns,
            engine_cycles,
            capacities,
        },
    })
}

fn read_drm_fdinfo_snapshot(
    now: Instant,
    target_pci_slot: Option<&str>,
    target_driver: &str,
    target_key: &str,
) -> FdinfoSnapshot {
    // SAFETY: `geteuid()` is always safe and returns the effective UID of the current process.
    let my_uid = unsafe { libc::geteuid() };
    let target_driver_lower = target_driver.to_ascii_lowercase();
    let mut clients: HashMap<u64, FdinfoClient> = HashMap::new();

    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return FdinfoSnapshot {
            at: now,
            target_key: target_key.to_owned(),
            clients,
        };
    };

    for entry in proc_entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if meta.uid() != my_uid {
            continue;
        }
        let Ok(fd_entries) = fs::read_dir(proc_dir.join("fd")) else {
            continue;
        };
        for fd_entry in fd_entries.flatten() {
            let Ok(link) = fs::read_link(fd_entry.path()) else {
                continue;
            };
            let Some(link_str) = link.to_str() else {
                continue;
            };
            if !link_str.starts_with("/dev/dri/renderD") && !link_str.starts_with("/dev/dri/card") {
                continue;
            }
            let fd_name = fd_entry.file_name();
            let Ok(raw) = fs::read_to_string(proc_dir.join("fdinfo").join(fd_name)) else {
                continue;
            };
            let Some(parsed) = parse_drm_fdinfo(&raw) else {
                continue;
            };
            let matches_gpu = match (target_pci_slot, parsed.pdev.as_deref()) {
                (Some(want_slot), Some(pdev)) => pdev.eq_ignore_ascii_case(want_slot),
                _ => parsed.driver == target_driver_lower,
            };
            if !matches_gpu {
                continue;
            }
            clients.entry(parsed.client_id).or_insert(parsed.client);
        }
    }

    FdinfoSnapshot {
        at: now,
        target_key: target_key.to_owned(),
        clients,
    }
}

fn compute_fdinfo_utilization(prev: &FdinfoSnapshot, cur: &FdinfoSnapshot) -> Option<u8> {
    let dt = cur.at.saturating_duration_since(prev.at);
    if dt < GPU_FDINFO_MIN_DT || dt > CPU_BASELINE_MAX_AGE {
        return None;
    }
    let dt_ns = dt.as_nanos();
    if dt_ns == 0 {
        return None;
    }

    let mut ns_deltas: HashMap<&str, (u128, u64)> = HashMap::new();
    let mut cyc_deltas: HashMap<&str, (u128, u128, u64)> = HashMap::new();
    let mut matched_any = false;

    for (cid, cur_client) in &cur.clients {
        let Some(prev_client) = prev.clients.get(cid) else {
            continue;
        };
        for (eng, &cur_ns) in &cur_client.engine_ns {
            if let Some(&prev_ns) = prev_client.engine_ns.get(eng) {
                matched_any = true;
                let cap = cur_client.capacities.get(eng).copied().unwrap_or(1).max(1);
                let entry = ns_deltas.entry(eng.as_str()).or_insert((0, cap));
                entry.0 = entry.0.saturating_add(u128::from(cur_ns.saturating_sub(prev_ns)));
                entry.1 = entry.1.max(cap);
            }
        }
        for (eng, &(cur_act, cur_tot)) in &cur_client.engine_cycles {
            if let Some(&(prev_act, prev_tot)) = prev_client.engine_cycles.get(eng)
                && cur_tot > prev_tot
            {
                matched_any = true;
                let cap = cur_client.capacities.get(eng).copied().unwrap_or(1).max(1);
                let entry = cyc_deltas.entry(eng.as_str()).or_insert((0, 0, cap));
                entry.0 = entry.0.saturating_add(u128::from(cur_act.saturating_sub(prev_act)));
                entry.1 = entry.1.max(u128::from(cur_tot - prev_tot));
                entry.2 = entry.2.max(cap);
            }
        }
    }

    if !matched_any {
        return None;
    }

    let mut max_pct: u8 = 0;
    for (_, (busy_ns, cap)) in ns_deltas {
        let denom = dt_ns.saturating_mul(u128::from(cap));
        if let Some(q) = busy_ns
            .saturating_mul(100)
            .saturating_add(denom / 2)
            .checked_div(denom)
        {
            max_pct = max_pct.max(q.min(100) as u8);
        }
    }
    for (_, (busy_cyc, tot_cyc, cap)) in cyc_deltas {
        let denom = tot_cyc.saturating_mul(u128::from(cap));
        if let Some(q) = busy_cyc
            .saturating_mul(100)
            .saturating_add(denom / 2)
            .checked_div(denom)
        {
            max_pct = max_pct.max(q.min(100) as u8);
        }
    }
    Some(max_pct)
}

// =========================================================================
// Universal PC fan speed detection (hwmon RPM -> ThinkPad ACPI -> PWM -> thermal cooling)
// =========================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
struct FanCandidate {
    hwmon_name: String,
    label: String,
    rpm: u32,
    max_rpm: Option<u32>,
}

fn fan_candidate_tier(c: &FanCandidate) -> u8 {
    let hw = c.hwmon_name.to_ascii_lowercase();
    let lbl = c.label.to_ascii_lowercase();
    let is_gpu = matches!(
        hw.as_str(),
        "amdgpu" | "radeon" | "nouveau" | "xe" | "i915" | "nvidia"
    ) || (lbl.contains("gpu") && !lbl.contains("cpu"));
    let is_pump = lbl.contains("pump") || lbl.contains("aio");
    let is_cpu = lbl.contains("cpu") || lbl.contains("proc");

    if c.rpm > 0 {
        if is_cpu && !is_pump && !is_gpu {
            0
        } else if !is_pump && !is_gpu {
            1
        } else if is_gpu && !is_pump {
            2
        } else {
            3
        }
    } else if !is_pump && !is_gpu {
        4
    } else if is_gpu {
        5
    } else {
        6
    }
}

fn select_primary_fan(candidates: &[FanCandidate]) -> Option<FanSpeed> {
    let best = candidates
        .iter()
        .min_by_key(|c| (fan_candidate_tier(c), std::cmp::Reverse(c.rpm)))?;
    Some(FanSpeed::from_rpm(best.rpm, best.max_rpm))
}

fn read_system_fan_speed() -> Option<FanSpeed> {
    if let Some(fan) = read_hwmon_fan_rpm() {
        return Some(fan);
    }
    if let Some(fan) = read_thinkpad_proc_fan() {
        return Some(fan);
    }
    if let Some(fan) = read_hwmon_pwm_fan_percent() {
        return Some(fan);
    }
    read_thermal_cooling_fan_percent()
}

fn read_hwmon_fan_rpm() -> Option<FanSpeed> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut candidates: Vec<FanCandidate> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let hwmon_name = read_trimmed(&dir.join("name")).unwrap_or_default();
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let fname = file.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            let Some(idx) = name
                .strip_prefix("fan")
                .and_then(|rest| rest.strip_suffix("_input"))
            else {
                continue;
            };
            if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if read_trimmed(&dir.join(format!("fan{idx}_fault"))).as_deref() == Some("1") {
                continue;
            }
            let Some(rpm) = read_u64(&file.path()).and_then(|v| u32::try_from(v).ok()) else {
                continue;
            };
            if rpm > 25_000 {
                continue;
            }
            let label = read_trimmed(&dir.join(format!("fan{idx}_label"))).unwrap_or_default();
            let max_rpm = read_u64(&dir.join(format!("fan{idx}_max")))
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&m| (1_000..=25_000).contains(&m));
            candidates.push(FanCandidate {
                hwmon_name: hwmon_name.clone(),
                label,
                rpm,
                max_rpm,
            });
        }
    }
    select_primary_fan(&candidates)
}

fn parse_thinkpad_proc_fan(raw: &str) -> Option<FanSpeed> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("speed:")
            && let Some(tok) = rest.split_whitespace().next()
            && let Ok(rpm) = tok.parse::<u32>()
            && rpm <= 25_000
        {
            return Some(FanSpeed::from_rpm(rpm, None));
        }
    }
    None
}

fn read_thinkpad_proc_fan() -> Option<FanSpeed> {
    let raw = fs::read_to_string("/proc/acpi/ibm/fan").ok()?;
    parse_thinkpad_proc_fan(&raw)
}

fn read_hwmon_pwm_fan_percent() -> Option<FanSpeed> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut best: Option<(u8, u8)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let hwmon_name = read_trimmed(&dir.join("name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if hwmon_name.contains("custom_fan_curve")
            || matches!(
                hwmon_name.as_str(),
                "nvme" | "spd5118" | "acpitz" | "k10temp" | "coretemp" | "acad"
            )
            || hwmon_name.starts_with("bat")
            || hwmon_name.starts_with("ucsi")
        {
            continue;
        }
        let is_gpu = matches!(
            hwmon_name.as_str(),
            "amdgpu" | "radeon" | "nouveau" | "xe" | "i915" | "nvidia"
        );
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let fname = file.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            let Some(idx) = name.strip_prefix("pwm") else {
                continue;
            };
            if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Some(val) = read_u64(&file.path()).filter(|&v| v <= 255) else {
                continue;
            };
            let pct = ((val * 100 + 127) / 255).min(100) as u8;
            let tier = match (is_gpu, pct > 0) {
                (false, true) => 0,
                (true, true) => 1,
                (false, false) => 2,
                (true, false) => 3,
            };
            if best.is_none_or(|(bt, bp)| (tier, std::cmp::Reverse(pct)) < (bt, std::cmp::Reverse(bp)))
            {
                best = Some((tier, pct));
            }
        }
    }
    best.map(|(_, pct)| FanSpeed::Percent(pct))
}

fn read_thermal_cooling_fan_percent() -> Option<FanSpeed> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut best: Option<u8> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("cooling_device") {
            continue;
        }
        let kind = read_trimmed(&dir.join("type"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !kind.contains("fan") {
            continue;
        }
        // Require multi-level fan states (`max_state > 1`); binary ACPI `max_state == 1` objects
        // frequently report 0 permanently on EC-controlled laptops.
        let Some(max_state) = read_u64(&dir.join("max_state")).filter(|&m| m > 1) else {
            continue;
        };
        let Some(cur_state) = read_u64(&dir.join("cur_state")).filter(|&c| c <= max_state) else {
            continue;
        };
        let pct = ((cur_state * 100 + max_state / 2) / max_state).min(100) as u8;
        best = Some(best.map_or(pct, |cur| cur.max(pct)));
    }
    best.map(FanSpeed::Percent)
}

fn compute_storage_percent(blocks: u64, bfree: u64, bavail: u64) -> Option<u8> {
    if blocks == 0 {
        return None;
    }
    let used = blocks.saturating_sub(bfree);
    let usable = used.saturating_add(bavail);
    if usable == 0 {
        return None;
    }
    let pct = used
        .saturating_mul(100)
        .saturating_add(usable / 2)
        / usable;
    Some(pct.min(100) as u8)
}

pub fn summarize_notifications(running: bool, entries: &[HistoryEntry]) -> NotificationStatus {
    if !running {
        return NotificationStatus {
            janodi_running: false,
            count: 0,
            latest: String::from("JANODI offline"),
        };
    }
    let count = entries.len();
    let latest = match entries.first() {
        Some(entry) => {
            let summary = entry.summary.trim();
            let app = entry.display_app();
            if summary.is_empty() || summary.eq_ignore_ascii_case(app) {
                app.to_owned()
            } else {
                format!("{summary} · {app}")
            }
        }
        None => String::from("All caught up"),
    };
    NotificationStatus {
        janodi_running: true,
        count,
        latest,
    }
}

fn read_trimmed(path: &std::path::Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn read_u64(path: &std::path::Path) -> Option<u64> {
    read_trimmed(path)?.parse::<u64>().ok()
}

pub fn read_battery() -> BatteryStatus {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return BatteryStatus::default();
    };

    let mut total_energy_now: u64 = 0;
    let mut total_energy_full: u64 = 0;
    let mut total_power_now: u64 = 0;
    let mut capacity_sum: u64 = 0;
    let mut battery_count: u64 = 0;
    let mut charging = false;
    let mut discharging = false;
    let mut full = false;

    for entry in entries.flatten() {
        let path = entry.path();
        if read_trimmed(&path.join("type")).as_deref() != Some("Battery") {
            continue;
        }
        // Ignore peripheral batteries (mice/headsets exposed via HID power_supply) when scope is Device.
        if read_trimmed(&path.join("scope")).as_deref() == Some("Device") {
            continue;
        }
        battery_count += 1;

        if let Some(cap) = read_u64(&path.join("capacity")) {
            capacity_sum += cap.min(100);
        }
        match read_trimmed(&path.join("status")).as_deref() {
            Some("Charging") => charging = true,
            Some("Discharging") => discharging = true,
            Some("Full") => full = true,
            _ => {}
        }

        if let (Some(now), Some(full_e)) = (
            read_u64(&path.join("energy_now")),
            read_u64(&path.join("energy_full")),
        ) {
            total_energy_now += now;
            total_energy_full += full_e;
            total_power_now += read_u64(&path.join("power_now")).unwrap_or(0);
        } else if let (Some(now), Some(full_c)) = (
            read_u64(&path.join("charge_now")),
            read_u64(&path.join("charge_full")),
        ) {
            total_energy_now += now;
            total_energy_full += full_c;
            total_power_now += read_u64(&path.join("current_now")).unwrap_or(0);
        }
    }

    if battery_count == 0 {
        return BatteryStatus::default();
    }

    let percent = total_energy_now
        .saturating_mul(100)
        .saturating_add(total_energy_full / 2)
        .checked_div(total_energy_full)
        .unwrap_or(capacity_sum / battery_count)
        .min(100) as u8;

    let kind = if charging {
        BatteryKind::Charging
    } else if discharging {
        BatteryKind::Discharging
    } else if full || percent >= 99 {
        BatteryKind::Full
    } else {
        BatteryKind::NotCharging
    };

    let (detail, eta) = match kind {
        BatteryKind::Charging => {
            if total_power_now > 0 && total_energy_full > total_energy_now {
                let mins =
                    ((total_energy_full - total_energy_now) as f64 / total_power_now as f64 * 60.0)
                        .round() as u64;
                let eta_str = format_duration_mins(mins);
                (format!("Charging · {eta_str} to full"), Some(eta_str))
            } else {
                (String::from("Charging"), None)
            }
        }
        BatteryKind::Discharging => {
            if total_power_now > 0 && total_energy_now > 0 {
                let mins =
                    (total_energy_now as f64 / total_power_now as f64 * 60.0).round() as u64;
                let eta_str = format_duration_mins(mins);
                (format!("{eta_str} left"), Some(eta_str))
            } else {
                (String::from("On battery"), None)
            }
        }
        BatteryKind::Full => (String::from("Full · Plugged in"), None),
        BatteryKind::NotCharging => (String::from("Plugged in"), None),
        BatteryKind::NoBattery => (String::from("AC Power"), None),
    };

    BatteryStatus {
        present: true,
        percent,
        kind,
        detail,
        eta,
    }
}

fn format_duration_mins(total_mins: u64) -> String {
    let clamped = total_mins.clamp(1, 99 * 60);
    let h = clamped / 60;
    let m = clamped % 60;
    if h == 0 {
        format!("{m}m")
    } else if m == 0 {
        format!("{h}h")
    } else {
        format!("{h}h {m:02}m")
    }
}

fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn wifi_enabled() -> Option<bool> {
    match run_stdout("nmcli", &["radio", "wifi"])?.trim() {
        "enabled" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

pub fn read_wifi() -> WifiStatus {
    let enabled = wifi_enabled().unwrap_or(true);

    if let Some(raw) = enabled
        .then(|| {
            run_stdout(
                "nmcli",
                &["-t", "-f", "ACTIVE,SSID,SIGNAL,FREQ", "dev", "wifi"],
            )
        })
        .flatten()
    {
        if let Some(status) = parse_nmcli_active_wifi(&raw, enabled) {
            return status;
        }
    }

    if let Some(raw) = run_stdout("nmcli", &["-t", "-f", "TYPE,STATE,CONNECTION", "dev"]) {
        for line in raw.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 3 && parts[0] == "ethernet" && parts[1] == "connected" {
                let name = if parts[2].is_empty() {
                    "Wired"
                } else {
                    parts[2]
                };
                return WifiStatus {
                    enabled,
                    connected: true,
                    wired: true,
                    label: String::from("Network"),
                    detail: if enabled {
                        format!("Wired · {name}")
                    } else {
                        format!("Wi-Fi off · {name}")
                    },
                };
            }
        }
    }

    WifiStatus {
        enabled,
        connected: false,
        wired: false,
        label: String::from("Wi-Fi"),
        detail: if enabled {
            String::from("Disconnected")
        } else {
            String::from("Off")
        },
    }
}

fn parse_nmcli_active_wifi(raw: &str, enabled: bool) -> Option<WifiStatus> {
    for line in raw.lines() {
        let mut fields = split_nmcli_terse(line);
        if fields.len() < 4 {
            continue;
        }
        let active = fields.remove(0);
        if active != "yes" {
            continue;
        }
        let ssid = fields.remove(0);
        let signal = fields.remove(0);
        let freq = fields.remove(0);
        let ssid_display = if ssid.trim().is_empty() {
            "Connected"
        } else {
            ssid.trim()
        };
        let band = freq
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(|mhz| {
                if mhz >= 5900 {
                    Some("6 GHz")
                } else if mhz >= 4900 {
                    Some("5 GHz")
                } else if mhz >= 2400 {
                    Some("2.4 GHz")
                } else {
                    None
                }
            });
        let detail = match band {
            Some(b) => format!("{ssid_display} · {b}"),
            None if !signal.is_empty() => format!("{ssid_display} · {signal}%"),
            None => ssid_display.to_owned(),
        };
        return Some(WifiStatus {
            enabled,
            connected: true,
            wired: false,
            label: String::from("Wi-Fi"),
            detail,
        });
    }
    None
}

/// Split `nmcli -t` colon-separated fields while unescaping `\:` sequences in SSIDs.
fn split_nmcli_terse(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                cur.push(next);
            }
        } else if ch == ':' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    out.push(cur);
    out
}

fn bluetooth_powered() -> Option<bool> {
    run_stdout("bluetoothctl", &["show"])?
        .lines()
        .find_map(|line| match line.trim() {
            "Powered: yes" => Some(true),
            "Powered: no" => Some(false),
            _ => None,
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PeripheralPower {
    mac_norm: Option<String>,
    name_lower: Option<String>,
    percent: Option<u8>,
    charging: bool,
}

/// Extract a normalized 12-hex-digit Bluetooth MAC address from strings such as
/// `AA:BB:CC:DD:EE:FF`, `ps-controller-battery-aa:bb:cc:dd:ee:ff`, or
/// `/org/freedesktop/UPower/devices/headset_dev_AA_BB_CC_DD_EE_FF`.
fn extract_normalized_mac(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 17 {
        for start in 0..=bytes.len() - 17 {
            let sep = bytes[start + 2];
            if !matches!(sep, b':' | b'-' | b'_') {
                continue;
            }
            let valid = (0..6).all(|octet| {
                let i = start + octet * 3;
                bytes[i].is_ascii_hexdigit()
                    && bytes[i + 1].is_ascii_hexdigit()
                    && (octet == 5 || bytes[i + 2] == sep)
            });
            if valid {
                let mut norm = String::with_capacity(12);
                for octet in 0..6 {
                    let i = start + octet * 3;
                    norm.push((bytes[i] as char).to_ascii_lowercase());
                    norm.push((bytes[i + 1] as char).to_ascii_lowercase());
                }
                return Some(norm);
            }
        }
    }
    let trimmed = raw.trim();
    if trimmed.len() == 12 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_ascii_lowercase());
    }
    None
}

fn parse_bluetoothctl_info(info: &str) -> (Option<String>, Option<u8>) {
    let mut icon = None;
    let mut battery = None;
    for line in info.lines() {
        let trimmed = line.trim();
        if icon.is_none()
            && let Some(rest) = trimmed.strip_prefix("Icon:")
        {
            let val = rest.trim();
            if !val.is_empty() {
                icon = Some(val.to_owned());
            }
        } else if battery.is_none()
            && let Some(rest) = trimmed.strip_prefix("Battery Percentage:")
            && let Some(inside) = rest.split('(').nth(1).and_then(|s| s.split(')').next())
            && let Ok(pct) = inside.trim().parse::<u8>()
        {
            battery = Some(pct.min(100));
        }
    }
    (icon, battery)
}

fn read_sysfs_device_power_supplies() -> Vec<PeripheralPower> {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if read_trimmed(&path.join("scope")).as_deref() != Some("Device") {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let mac_norm = extract_normalized_mac(&dir_name)
            .or_else(|| {
                read_trimmed(&path.join("serial_number"))
                    .as_deref()
                    .and_then(extract_normalized_mac)
            })
            .or_else(|| {
                read_trimmed(&path.join("device/uniq"))
                    .as_deref()
                    .and_then(extract_normalized_mac)
            });
        let name_lower = read_trimmed(&path.join("model_name"))
            .or_else(|| read_trimmed(&path.join("device/name")))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let percent = read_u64(&path.join("capacity")).map(|v| v.min(100) as u8);
        let charging = matches!(read_trimmed(&path.join("status")).as_deref(), Some("Charging"));
        out.push(PeripheralPower {
            mac_norm,
            name_lower,
            percent,
            charging,
        });
    }
    out
}

fn read_upower_device_power_supplies() -> Vec<PeripheralPower> {
    let Ok(conn) = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) else {
        return Vec::new();
    };
    let Ok(reply) = conn.call_sync(
        Some("org.freedesktop.UPower"),
        "/org/freedesktop/UPower",
        "org.freedesktop.UPower",
        "EnumerateDevices",
        None,
        None,
        DBusCallFlags::NONE,
        600,
        gio::Cancellable::NONE,
    ) else {
        return Vec::new();
    };
    let paths_var = reply.child_value(0);
    let mut out = Vec::new();
    for i in 0..paths_var.n_children() {
        let p_var = paths_var.child_value(i);
        let Some(obj_path) = p_var.str() else {
            continue;
        };
        // Skip system AC adapters, main laptop batteries, and aggregate display device.
        if obj_path.contains("line_power_")
            || obj_path.contains("DisplayDevice")
            || obj_path.contains("battery_BAT")
        {
            continue;
        }
        let Ok(props_reply) = conn.call_sync(
            Some("org.freedesktop.UPower"),
            obj_path,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&("org.freedesktop.UPower.Device",).to_variant()),
            None,
            DBusCallFlags::NONE,
            400,
            gio::Cancellable::NONE,
        ) else {
            continue;
        };
        let dict = props_reply.child_value(0);
        let mut is_present = true;
        let mut dev_type: u32 = 0;
        let mut state: u32 = 0;
        let mut pct: Option<u8> = None;
        let mut serial = String::new();
        let mut native_path = String::new();
        let mut model = String::new();
        for j in 0..dict.n_children() {
            let kv = dict.child_value(j);
            let k_var = kv.child_value(0);
            let Some(key) = k_var.str() else {
                continue;
            };
            let val = kv.child_value(1).get::<Variant>().unwrap_or_else(|| kv.child_value(1));
            match key {
                "IsPresent" => {
                    if let Some(b) = val.get::<bool>() {
                        is_present = b;
                    }
                }
                "Type" => {
                    if let Some(t) = val.get::<u32>() {
                        dev_type = t;
                    }
                }
                "State" => {
                    if let Some(s) = val.get::<u32>() {
                        state = s;
                    }
                }
                "Percentage" => {
                    if let Some(p) = val.get::<f64>()
                        && p.is_finite()
                        && p >= 0.0
                    {
                        pct = Some(p.round().clamp(0.0, 100.0) as u8);
                    }
                }
                "Serial" => {
                    if let Some(s) = val.str() {
                        serial = s.to_owned();
                    }
                }
                "NativePath" => {
                    if let Some(s) = val.str() {
                        native_path = s.to_owned();
                    }
                }
                "Model" => {
                    if let Some(s) = val.str() {
                        model = s.to_owned();
                    }
                }
                _ => {}
            }
        }
        // UPower Type: 1 = LinePower, 2 = Battery (laptop), >= 3 are UPS/Monitor/Mouse/Keyboard/
        // Phone/MediaPlayer/Tablet/Computer/GamingInput/Pen/Touchpad/Modem/Network/Headset/Speakers/Headphones...
        if !is_present || matches!(dev_type, 1 | 2) {
            continue;
        }
        let mac_norm = extract_normalized_mac(&serial)
            .or_else(|| extract_normalized_mac(&native_path))
            .or_else(|| extract_normalized_mac(obj_path));
        let name_lower = {
            let trimmed = model.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
        };
        if mac_norm.is_none() && name_lower.is_none() {
            continue;
        }
        // UPower State: 1 = Charging
        let charging = state == 1;
        out.push(PeripheralPower {
            mac_norm,
            name_lower,
            percent: pct,
            charging,
        });
    }
    out
}

fn match_peripheral_power<'a>(
    supplies: &'a [PeripheralPower],
    mac: &str,
    name: &str,
) -> Option<&'a PeripheralPower> {
    if let Some(target_mac) = extract_normalized_mac(mac)
        && let Some(hit) = supplies
            .iter()
            .find(|p| p.mac_norm.as_deref() == Some(target_mac.as_str()))
    {
        return Some(hit);
    }
    let target_name = name.trim().to_ascii_lowercase();
    if target_name.len() >= 3 {
        if let Some(hit) = supplies.iter().find(|p| {
            p.name_lower.as_deref().is_some_and(|n| {
                n == target_name || n.contains(&target_name) || target_name.contains(n)
            })
        }) {
            return Some(hit);
        }
    }
    None
}

pub fn read_bluetooth() -> BluetoothStatus {
    if bluetooth_powered() != Some(true) {
        return BluetoothStatus::default();
    }

    let connected_raw = run_stdout("bluetoothctl", &["devices", "Connected"]).unwrap_or_default();
    let devices: Vec<(String, String)> = connected_raw
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("Device ")?;
            let (mac, name) = rest.split_once(' ')?;
            Some((mac.to_owned(), name.trim().to_owned()))
        })
        .collect();

    if devices.is_empty() {
        return BluetoothStatus {
            powered: true,
            connected: false,
            detail: String::from("On · Idle"),
            devices: Vec::new(),
        };
    }

    let mut peripheral_power = read_sysfs_device_power_supplies();
    let upower_supplies = read_upower_device_power_supplies();
    for entry in upower_supplies {
        if let Some(existing) = peripheral_power.iter_mut().find(|p| {
            p.mac_norm.is_some() && p.mac_norm == entry.mac_norm
        }) {
            existing.charging |= entry.charging;
            if existing.percent.is_none() {
                existing.percent = entry.percent;
            }
        } else {
            peripheral_power.push(entry);
        }
    }

    let mut resolved = Vec::with_capacity(devices.len());
    for (idx, (mac, name)) in devices.into_iter().enumerate() {
        let (icon_hint, bt_battery) = if idx < 4 {
            run_stdout("bluetoothctl", &["info", &mac])
                .map(|info| parse_bluetoothctl_info(&info))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        let kind = BluetoothDeviceKind::from_bluez(icon_hint.as_deref(), &name);
        let power_hit = match_peripheral_power(&peripheral_power, &mac, &name);
        let battery = bt_battery.or_else(|| power_hit.and_then(|p| p.percent));
        let charging = power_hit.is_some_and(|p| p.charging) && battery.is_some();
        resolved.push(BluetoothDevice {
            mac,
            name,
            kind,
            battery,
            charging,
        });
    }

    let primary = &resolved[0];
    let extra = resolved.len().saturating_sub(1);
    let detail = if extra > 0 {
        format!("{} + {extra}", primary.name)
    } else if let Some(pct) = primary.battery {
        format!("{} · {pct}%", primary.name)
    } else {
        primary.name.clone()
    };

    BluetoothStatus {
        powered: true,
        connected: true,
        detail,
        devices: resolved,
    }
}

/// Spawn `recircles --run <menu>` with an optional `REISLAND_MORPH` handoff payload
/// (checking `$RECIRCLES_BIN`, `$PATH`, then `~/.cargo/bin/recircles`).
pub fn launch_recircles_menu(menu: &str, morph_env: Option<&str>) -> Result<Child, String> {
    let candidates: Vec<PathBuf> = {
        let mut list = Vec::with_capacity(3);
        if let Some(custom) = env::var_os("RECIRCLES_BIN").filter(|v| !v.is_empty()) {
            list.push(PathBuf::from(custom));
        }
        list.push(PathBuf::from("recircles"));
        if let Some(home) = env::var_os("HOME") {
            list.push(PathBuf::from(home).join(".cargo/bin/recircles"));
        }
        list
    };
    for bin in candidates {
        let mut cmd = Command::new(&bin);
        let picker = menu == "pick-files";
        if picker {
            cmd.arg("--pick-files");
        } else {
            cmd.args(["--run", menu]);
        }
        cmd.stdin(Stdio::null())
            .stdout(if picker {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null());
        if let Some(payload) = morph_env {
            cmd.env(crate::morph_ipc::MORPH_ENV_VAR, payload);
        }
        if let Ok(child) = cmd.spawn() {
            return Ok(child);
        }
    }
    Err(String::from("recircles not found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nmcli_terse_with_escaped_colons() {
        let raw = "no:OtherNet:44:2412 MHz\nyes:Reko\\:5G:88:5180 MHz\n";
        let status = parse_nmcli_active_wifi(raw, true).unwrap();
        assert!(status.connected);
        assert_eq!(status.detail, "Reko:5G · 5 GHz");
    }

    #[test]
    fn formats_battery_durations() {
        assert_eq!(format_duration_mins(0), "1m");
        assert_eq!(format_duration_mins(42), "42m");
        assert_eq!(format_duration_mins(60), "1h");
        assert_eq!(format_duration_mins(260), "4h 20m");
    }

    #[test]
    fn parses_proc_stat_and_computes_cpu_delta() {
        let s1 = parse_proc_stat_cpu(
            "cpu  100 20 30 800 50 0 0 0 0 0\ncpu0 50 10 15 400 25 0 0 0 0 0\n",
        )
        .unwrap();
        assert_eq!(s1.total, 1000);
        assert_eq!(s1.idle, 850);

        let s2 = parse_proc_stat_cpu("cpu  130 20 50 930 70 0 0 0 99 99\n").unwrap();
        // Delta total = 200, delta idle = 150 -> busy = 50 -> 25%
        assert_eq!(s2.usage_percent(s1), Some(25));
        assert_eq!(s1.usage_percent(s1), None);
        assert!(parse_proc_stat_cpu("cpu0 1 2 3 4\n").is_none());
    }

    #[test]
    fn parses_proc_meminfo_percent() {
        let raw = "\
MemTotal:       16384000 kB
MemFree:         2000000 kB
MemAvailable:    6553600 kB
Buffers:          500000 kB
Cached:          4000000 kB
";
        // Used = 9_830_400 / 16_384_000 = 60%
        assert_eq!(parse_proc_meminfo_percent(raw), Some(60));

        // Fallback when MemAvailable is absent.
        let legacy = "\
MemTotal:       1000 kB
MemFree:         200 kB
Buffers:         100 kB
Cached:          200 kB
";
        assert_eq!(parse_proc_meminfo_percent(legacy), Some(50));
        assert_eq!(parse_proc_meminfo_percent("MemTotal: 0 kB\n"), None);
    }

    #[test]
    fn computes_storage_percent_matching_df() {
        // 100 total, 45 free (40 available to non-root) -> used = 55, usable = 95 -> 58%
        assert_eq!(compute_storage_percent(100, 45, 40), Some(58));
        assert_eq!(compute_storage_percent(100, 100, 100), Some(0));
        assert_eq!(compute_storage_percent(100, 0, 0), Some(100));
        assert_eq!(compute_storage_percent(0, 0, 0), None);
    }

    #[test]
    fn parses_millidegrees_cpu_temperatures() {
        assert_eq!(parse_millidegrees_c("66250\n"), Some(66));
        assert_eq!(parse_millidegrees_c("91600"), Some(92));
        assert_eq!(parse_millidegrees_c("0"), None);
        assert_eq!(parse_millidegrees_c("200000"), None);
    }

    #[test]
    fn classifies_bluetooth_device_kinds_and_parses_info() {
        assert_eq!(
            BluetoothDeviceKind::from_bluez(Some("audio-headphones"), "WH-1000XM5"),
            BluetoothDeviceKind::Headphones
        );
        assert_eq!(
            BluetoothDeviceKind::from_bluez(Some("audio-headset"), "AirPods Pro 2"),
            BluetoothDeviceKind::Earbuds
        );
        assert_eq!(
            BluetoothDeviceKind::from_bluez(Some("input-gaming"), "DualSense Wireless Controller"),
            BluetoothDeviceKind::Controller
        );
        assert_eq!(
            BluetoothDeviceKind::from_bluez(Some("input-mouse"), "MX Master 3S"),
            BluetoothDeviceKind::Mouse
        );
        assert_eq!(
            BluetoothDeviceKind::from_bluez(None, "Keychron K2"),
            BluetoothDeviceKind::Keyboard
        );
        assert_eq!(
            BluetoothDeviceKind::from_bluez(Some("audio-card"), "JBL Flip 6"),
            BluetoothDeviceKind::Speaker
        );
        assert_eq!(
            BluetoothDeviceKind::from_bluez(None, "Mystery Gadget"),
            BluetoothDeviceKind::Generic
        );

        let sample_info = "\
Device AA:BB:CC:DD:EE:FF (public)
\tName: WH-1000XM5
\tIcon: audio-headphones
\tConnected: yes
\tBattery Percentage: 0x52 (82)
";
        assert_eq!(
            parse_bluetoothctl_info(sample_info),
            (Some(String::from("audio-headphones")), Some(82))
        );
    }

    #[test]
    fn matches_bluetooth_peripheral_power_by_mac_or_name() {
        assert_eq!(
            extract_normalized_mac("ps-controller-battery-AA:BB:CC:DD:EE:FF"),
            Some(String::from("aabbccddeeff"))
        );
        assert_eq!(
            extract_normalized_mac("/org/freedesktop/UPower/devices/headset_dev_11_22_33_44_55_66"),
            Some(String::from("112233445566"))
        );

        let supplies = vec![
            PeripheralPower {
                mac_norm: Some(String::from("aabbccddeeff")),
                name_lower: Some(String::from("dualsense wireless controller")),
                percent: Some(64),
                charging: true,
            },
            PeripheralPower {
                mac_norm: None,
                name_lower: Some(String::from("mx master 3s")),
                percent: Some(14),
                charging: false,
            },
        ];
        let hit_mac = match_peripheral_power(&supplies, "AA:BB:CC:DD:EE:FF", "DualSense").unwrap();
        assert!(hit_mac.charging);
        assert_eq!(hit_mac.percent, Some(64));

        let hit_name =
            match_peripheral_power(&supplies, "99:88:77:66:55:44", "MX Master 3S").unwrap();
        assert!(!hit_name.charging);
        assert_eq!(hit_name.percent, Some(14));
    }

    #[test]
    fn parses_power_profile_outputs_and_builds_dbus_set_variant() {
        let ppd_out = "\
* performance:
    CpuDriver:  amd_pstate
    PlatformDriver: platform_profile
  balanced:
    CpuDriver:  amd_pstate
  power-saver:
    CpuDriver:  amd_pstate
";
        let status = parse_powerprofilesctl_list(ppd_out).unwrap();
        assert!(status.available);
        assert_eq!(status.active, Some(PowerProfile::Performance));
        assert_eq!(status.profiles, PowerProfile::ALL);
        assert_eq!(status.active_index(), Some(2));

        let two_profile_choices = parse_platform_profile_choices("balanced low-power\n");
        assert_eq!(
            two_profile_choices,
            vec![PowerProfile::PowerSaver, PowerProfile::Balanced]
        );

        assert_eq!(
            parse_asusctl_profile_get("Active profile is Quiet\n"),
            Some(PowerProfile::PowerSaver)
        );
        assert_eq!(
            parse_asusctl_profile_get("Active profile: Performance"),
            Some(PowerProfile::Performance)
        );

        let v = power_profile_set_variant(
            "org.freedesktop.UPower.PowerProfiles",
            PowerProfile::Performance,
        );
        assert_eq!(v.type_().as_str(), "(ssv)");
    }

    #[test]
    fn classifies_discrete_vs_integrated_gpus_across_vendors() {
        // Explicit Linux 7.5+ drm `gpu_type` takes precedence over heuristics.
        assert!(classify_gpu_is_discrete(
            Some("discrete"),
            None,
            Some(PCI_VENDOR_AMD),
            Some(0x030000),
            Some("0000:06:00.0"),
            true,
            false
        ));
        assert!(!classify_gpu_is_discrete(
            Some("integrated"),
            None,
            Some(PCI_VENDOR_NVIDIA),
            Some(0x030000),
            Some("0000:01:00.0"),
            false,
            true
        ));

        // NVIDIA PCIe dGPU (VGA or 3D controller).
        assert!(classify_gpu_is_discrete(
            None,
            None,
            Some(PCI_VENDOR_NVIDIA),
            Some(0x030000),
            Some("0000:01:00.0"),
            false,
            false
        ));
        assert!(classify_gpu_is_discrete(
            None,
            None,
            Some(PCI_VENDOR_NVIDIA),
            Some(0x030200),
            Some("0000:01:00.0"),
            false,
            false
        ));

        // Intel iGPU on root bus 00:02.0 vs Intel Arc dGPU behind a PCIe bridge.
        assert!(!classify_gpu_is_discrete(
            None,
            None,
            Some(PCI_VENDOR_INTEL),
            Some(0x030000),
            Some("0000:00:02.0"),
            false,
            false
        ));
        assert!(classify_gpu_is_discrete(
            None,
            None,
            Some(PCI_VENDOR_INTEL),
            Some(0x030000),
            Some("0000:03:00.0"),
            false,
            false
        ));

        // AMD Zen APU (shares slot with 0x1022 SoC siblings) vs AMD discrete card.
        assert!(!classify_gpu_is_discrete(
            None,
            None,
            Some(PCI_VENDOR_AMD),
            Some(0x030000),
            Some("0000:06:00.0"),
            true,
            false
        ));
        assert!(classify_gpu_is_discrete(
            None,
            None,
            Some(PCI_VENDOR_AMD),
            Some(0x030000),
            Some("0000:03:00.0"),
            false,
            true
        ));

        // Non-PCI ARM/SoC GPU is integrated.
        assert!(!classify_gpu_is_discrete(
            None, None, None, None, None, false, false
        ));

        // Priority sort always puts real dGPU ahead of iGPU and virtual/BMC adapters.
        let mut list = vec![
            GpuDevice {
                pci_slot: Some(String::from("0000:00:02.0")),
                sysfs_dev: PathBuf::from("/nonexistent/igpu"),
                driver: String::from("i915"),
                vendor: Some(PCI_VENDOR_INTEL),
                is_discrete: false,
                is_virtual: false,
                boot_vga: true,
            },
            GpuDevice {
                pci_slot: Some(String::from("0000:04:00.0")),
                sysfs_dev: PathBuf::from("/nonexistent/bmc"),
                driver: String::from("ast"),
                vendor: Some(0x1a03),
                is_discrete: true,
                is_virtual: true,
                boot_vga: false,
            },
            GpuDevice {
                pci_slot: Some(String::from("0000:01:00.0")),
                sysfs_dev: PathBuf::from("/nonexistent/dgpu"),
                driver: String::from("nvidia"),
                vendor: Some(PCI_VENDOR_NVIDIA),
                is_discrete: true,
                is_virtual: false,
                boot_vga: false,
            },
        ];
        sort_gpus_by_priority(&mut list);
        assert_eq!(list[0].driver, "nvidia");
        assert_eq!(list[1].driver, "i915");
        assert_eq!(list[2].driver, "ast");
    }

    #[test]
    fn parses_drm_fdinfo_and_computes_i915_and_xe_gpu_utilization() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        // Intel i915 nanosecond engine accounting.
        let p0 = parse_drm_fdinfo(
            "\
drm-driver:\ti915
drm-pdev:\t0000:00:02.0
drm-client-id:\t12
drm-engine-render:\t1000000000 ns
drm-engine-video:\t500000000 ns
",
        )
        .unwrap();
        let p1 = parse_drm_fdinfo(
            "\
drm-driver:\ti915
drm-pdev:\t0000:00:02.0
drm-client-id:\t12
drm-engine-render:\t1450000000 ns
drm-engine-video:\t550000000 ns
",
        )
        .unwrap();
        let snap0 = FdinfoSnapshot {
            at: t0,
            target_key: String::from("pci:0000:00:02.0"),
            clients: HashMap::from([(p0.client_id, p0.client)]),
        };
        let snap1 = FdinfoSnapshot {
            at: t1,
            target_key: String::from("pci:0000:00:02.0"),
            clients: HashMap::from([(p1.client_id, p1.client)]),
        };
        // +450ms over 1000ms on render engine -> 45%.
        assert_eq!(compute_fdinfo_utilization(&snap0, &snap1), Some(45));

        // Intel xe cycle-based engine accounting.
        let x0 = parse_drm_fdinfo(
            "\
drm-driver:\txe
drm-pdev:\t0000:03:00.0
drm-client-id:\t7
drm-cycles-rcs:\t1000
drm-total-cycles-rcs:\t10000
drm-engine-capacity-rcs:\t1
",
        )
        .unwrap();
        let x1 = parse_drm_fdinfo(
            "\
drm-driver:\txe
drm-pdev:\t0000:03:00.0
drm-client-id:\t7
drm-cycles-rcs:\t1620
drm-total-cycles-rcs:\t11000
drm-engine-capacity-rcs:\t1
",
        )
        .unwrap();
        let xsnap0 = FdinfoSnapshot {
            at: t0,
            target_key: String::from("pci:0000:03:00.0"),
            clients: HashMap::from([(x0.client_id, x0.client)]),
        };
        let xsnap1 = FdinfoSnapshot {
            at: t1,
            target_key: String::from("pci:0000:03:00.0"),
            clients: HashMap::from([(x1.client_id, x1.client)]),
        };
        // 620 / 1000 cycles -> 62%.
        assert_eq!(compute_fdinfo_utilization(&xsnap0, &xsnap1), Some(62));

        // Parse nvidia-smi CSV including laptop `[N/A]` fan column.
        assert_eq!(
            parse_nvidia_smi_csv("37, [N/A]\n", true),
            Some((37, None))
        );
        assert_eq!(
            parse_nvidia_smi_csv("82, 64\n", true),
            Some((82, Some(FanSpeed::Percent(64))))
        );
        assert_eq!(parse_devfreq_load("48@600000000"), Some(48));
    }

    #[test]
    fn ranks_pc_fans_universally_across_desktop_laptop_and_zero_rpm() {
        // Desktop motherboard with empty 0-RPM headers, CPU fan, case fan, AIO pump, and GPU fan.
        let desktop = vec![
            FanCandidate {
                hwmon_name: String::from("nct6775"),
                label: String::from("fan1"),
                rpm: 0,
                max_rpm: None,
            },
            FanCandidate {
                hwmon_name: String::from("nct6775"),
                label: String::from("AIO Pump"),
                rpm: 2900,
                max_rpm: None,
            },
            FanCandidate {
                hwmon_name: String::from("nct6775"),
                label: String::from("Chassis Fan 1"),
                rpm: 900,
                max_rpm: None,
            },
            FanCandidate {
                hwmon_name: String::from("nct6775"),
                label: String::from("CPU Fan"),
                rpm: 1250,
                max_rpm: Some(2500),
            },
            FanCandidate {
                hwmon_name: String::from("amdgpu"),
                label: String::from(""),
                rpm: 1800,
                max_rpm: None,
            },
        ];
        assert_eq!(
            select_primary_fan(&desktop),
            Some(FanSpeed::Rpm {
                rpm: 1250,
                load_percent: 50,
            })
        );

        // Laptop in passive 0-RPM silent mode still reports 0 RPM (distinct from unavailable).
        let silent_laptop = vec![
            FanCandidate {
                hwmon_name: String::from("asus"),
                label: String::from("cpu_fan"),
                rpm: 0,
                max_rpm: None,
            },
            FanCandidate {
                hwmon_name: String::from("asus"),
                label: String::from("gpu_fan"),
                rpm: 0,
                max_rpm: None,
            },
        ];
        assert_eq!(
            select_primary_fan(&silent_laptop),
            Some(FanSpeed::Rpm {
                rpm: 0,
                load_percent: 0,
            })
        );

        // Unlabeled desktop Super I/O skips empty fan1=0 and picks active fan2=1350.
        let unlabeled = vec![
            FanCandidate {
                hwmon_name: String::from("it8728"),
                label: String::new(),
                rpm: 0,
                max_rpm: None,
            },
            FanCandidate {
                hwmon_name: String::from("it8728"),
                label: String::new(),
                rpm: 1350,
                max_rpm: None,
            },
        ];
        assert_eq!(
            select_primary_fan(&unlabeled),
            Some(FanSpeed::from_rpm(1350, None))
        );

        // ThinkPad `/proc/acpi/ibm/fan` fallback parser.
        assert_eq!(
            parse_thinkpad_proc_fan("status:\t\tenabled\nspeed:\t\t2850\nlevel:\t\tauto\n"),
            Some(FanSpeed::from_rpm(2850, None))
        );

        // Thermal zone classifier excludes non-CPU sensors (Wi-Fi, NVMe, INT3400).
        assert_eq!(classify_thermal_zone_rank("x86_pkg_temp"), Some(0));
        assert_eq!(classify_thermal_zone_rank("acpitz"), Some(1));
        assert_eq!(classify_thermal_zone_rank("iwlwifi_1"), None);
        assert_eq!(classify_thermal_zone_rank("int3400 thermal"), None);
    }

    #[test]
    fn live_resource_sampler_produces_bounded_readings() {
        let now = Instant::now();
        let initial = read_initial_resources();
        if let Some(p) = initial.gpu_percent {
            assert!(p <= 100);
        }
        if let Some(t) = initial.cpu_temp_c {
            assert!((5..=125).contains(&t));
        }

        let mut sampler = ResourceSampler::new(now);
        let (usage, _) = sampler.sample(now, Duration::ZERO, true);
        if let Some(p) = usage.cpu_percent {
            assert!(p <= 100);
        }
        if let Some(p) = usage.ram_percent {
            assert!(p <= 100);
        }
        if let Some(p) = usage.storage_percent {
            assert!(p <= 100);
        }
        if let Some(p) = usage.gpu_percent {
            assert!(p <= 100);
        }
        if let Some(fan) = usage.fan_speed {
            assert!(fan.load_percent() <= 100);
        }
    }
}
