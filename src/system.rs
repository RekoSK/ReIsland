//! Lightweight system telemetry (Battery, CPU, RAM, Storage, Wi-Fi, Bluetooth, Notifications)
//! and detached `recircles --run <menu>` launcher.

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gtk::gio::{self, DBusCallFlags};
use gtk::glib::Variant;
use gtk::prelude::ToVariant;
use reko_lib::notification_history::HistoryEntry;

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
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemSnapshot {
    pub wifi: WifiStatus,
    pub bluetooth: BluetoothStatus,
    pub battery: BatteryStatus,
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
            resources: ResourceUsage {
                cpu_percent: Some(24),
                ram_percent: Some(61),
                storage_percent: Some(54),
                cpu_temp_c: Some(54),
            },
            notifications: NotificationStatus {
                janodi_running: true,
                count: 3,
                latest: String::from("Alex · Messages"),
            },
        }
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

pub fn poll_battery_wifi_bt() -> (BatteryStatus, WifiStatus, BluetoothStatus) {
    (read_battery(), read_wifi(), read_bluetooth())
}

/// Instant, zero-subprocess initial snapshot for startup (RAM and root storage are immediate;
/// CPU needs two `/proc/stat` samples and fills in on the first poller tick).
pub fn read_initial_resources() -> ResourceUsage {
    ResourceUsage {
        cpu_percent: None,
        ram_percent: read_ram_percent(),
        storage_percent: read_storage_percent(),
        cpu_temp_c: read_cpu_temp_celsius(),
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

/// Stateful, low-overhead sampler for CPU (`/proc/stat`), RAM (`/proc/meminfo`), and root
/// storage (`statvfs("/")`). Reuses the previous CPU sample across ticks and caches storage
/// behind a TTL so expanded polling touches only a few hundred bytes of `/proc`.
pub struct ResourceSampler {
    prev_cpu: Option<(CpuSample, Instant)>,
    last_storage: Option<(Option<u8>, Instant)>,
    last_usage: ResourceUsage,
}

/// If the previous `/proc/stat` sample is older than this (e.g. the panel was collapsed),
/// reset the baseline and request a brief follow-up sample instead of reporting a stale average.
const CPU_BASELINE_MAX_AGE: Duration = Duration::from_secs(12);

impl ResourceSampler {
    pub fn new(now: Instant) -> Self {
        let cpu = read_cpu_sample().map(|sample| (sample, now));
        let ram_percent = read_ram_percent();
        let storage_percent = read_storage_percent();
        let cpu_temp_c = read_cpu_temp_celsius();
        Self {
            prev_cpu: cpu,
            last_storage: Some((storage_percent, now)),
            last_usage: ResourceUsage {
                cpu_percent: None,
                ram_percent,
                storage_percent,
                cpu_temp_c,
            },
        }
    }

    /// Sample RAM (always), CPU temp (always), storage (when `storage_ttl` has expired), and CPU delta.
    /// Returns `(usage, needs_cpu_warmup)` where `needs_cpu_warmup` is `true` when the CPU
    /// baseline was missing or stale and a short follow-up sample should be scheduled.
    pub fn sample(&mut self, now: Instant, storage_ttl: Duration) -> (ResourceUsage, bool) {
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

        let usage = ResourceUsage {
            cpu_percent,
            ram_percent,
            storage_percent,
            cpu_temp_c,
        };
        self.last_usage = usage;
        (usage, needs_warmup)
    }

    /// Lightweight CPU-only sample used after a brief warmup delay on panel expand.
    pub fn sample_cpu_only(&mut self, now: Instant) -> ResourceUsage {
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
        self.last_usage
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
    (10..=125).contains(&c).then_some(c as u8)
}

fn read_hwmon_cpu_temp() -> Option<u8> {
    const PRIORITY_DRIVERS: [&str; 9] = [
        "k10temp",
        "zenpower",
        "coretemp",
        "cpu_thermal",
        "x86_pkg_temp",
        "soc_thermal",
        "thinkpad",
        "dell_smm",
        "asus-ec-sensors",
    ];
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut best: Option<(usize, u8)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = read_trimmed(&dir.join("name")) else {
            continue;
        };
        let Some(rank) = PRIORITY_DRIVERS.iter().position(|&drv| drv == name) else {
            continue;
        };
        let Some(temp) = pick_hwmon_temp(&dir) else {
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

fn pick_hwmon_temp(dir: &std::path::Path) -> Option<u8> {
    let mut fallback: Option<u8> = None;
    for idx in 1..=8 {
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
            if lower.contains("tctl")
                || lower.contains("tdie")
                || lower.contains("package")
                || lower == "cpu"
            {
                return Some(temp);
            }
        }
    }
    fallback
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
        let lower = kind.to_ascii_lowercase();
        let rank = if lower.contains("x86_pkg_temp") || lower.contains("cpu") {
            0
        } else if lower.contains("acpitz") {
            1
        } else {
            2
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
}
