//! Compact status pill model, priority/expiration controller, and state-transition detectors
//! for ReIsland's immersive clock replacements (Wi-Fi, Bluetooth, Battery, Power Profile,
//! Thermals/Memory, Volume, Audio Output, Brightness, USB/Monitors, Clipboard).
//!
//! Designed cleanly so future live/toggle/script activities (#13 peripherals, #10 recording,
//! #19 toggles, #21 custom D-Bus/CLI hooks) slot directly into the same [`StatusController`].

use std::collections::HashSet;
use std::time::{Duration, Instant};

use reko_lib::appearance::{lerp_rgb, Palette, Rgb};

use crate::hyprland::MonitorInfo;
use crate::system::{
    BatteryKind, BatteryStatus, BluetoothDevice, BluetoothDeviceKind, BluetoothStatus,
    SystemSnapshot, WifiStatus,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusKey {
    Wifi,
    Bluetooth,
    Charging,
    BatteryFull,
    LowBattery,
    CriticalBattery,
    PowerProfile,
    Thermal,
    MemoryPressure,
    StoragePressure,
    Volume,
    AudioOutput,
    Brightness,
    KeyboardBrightness,
    Usb,
    Monitor,
    Clipboard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusPriority {
    /// Background sticky activities (below transient events & OSDs; ready for future #10/#21).
    #[allow(dead_code)]
    Live = 0,
    /// Transient status events (Wi-Fi, Bluetooth, Charging, Low Battery, USB, Monitor, Clipboard...).
    Event = 1,
    /// Instant interactive OSDs (Volume, Brightness, Keyboard Light).
    Osd = 2,
    /// Sticky critical alerts (e.g. Critical Battery <= 10%).
    Critical = 3,
}

fn palette_is_light(p: &Palette) -> bool {
    let (r, g, b) = p.ring_fill();
    0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusAccent {
    /// Single cohesive ReIsland accent (`palette.accent_action`) for normal/active states.
    Action,
    /// Theme-harmonized charging sage-emerald (`$emil-design-eng`).
    Charging,
    /// Theme-harmonized low-battery warm crimson-coral (`$emil-design-eng`).
    LowBattery,
    /// Warning/error/critical/disconnected semantic accent (`palette.accent_windows`).
    Warning,
}

impl StatusAccent {
    pub fn rgb(self, p: &Palette) -> Rgb {
        match self {
            Self::Action => p.accent_action,
            Self::Charging => {
                if palette_is_light(p) {
                    lerp_rgb(p.accent_wifi, (0.110, 0.549, 0.345), 0.65)
                } else {
                    lerp_rgb(p.accent_wifi, (0.361, 0.831, 0.541), 0.52)
                }
            }
            Self::LowBattery => {
                if palette_is_light(p) {
                    lerp_rgb(p.accent_windows, (0.788, 0.220, 0.196), 0.62)
                } else {
                    lerp_rgb(p.accent_windows, (0.937, 0.325, 0.310), 0.68)
                }
            }
            Self::Warning => p.accent_windows,
        }
    }
}

/// Shared `$emil-design-eng` theme-harmonized Bluetooth battery color used by both
/// the compact Small View pill and the expanded Big View framed Bento card.
pub fn bt_battery_color(p: &Palette, battery: Option<u8>, charging: bool) -> Rgb {
    if let Some(pct) = battery {
        if charging {
            return StatusAccent::Charging.rgb(p);
        }
        if pct <= LOW_BATTERY_PCT {
            return StatusAccent::LowBattery.rgb(p);
        }
    }
    p.accent_action
}

pub fn is_bt_low_battery(battery: Option<u8>, charging: bool) -> bool {
    !charging && battery.is_some_and(|pct| pct <= LOW_BATTERY_PCT)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusIcon {
    Wifi,
    WifiOff,
    Ethernet,
    #[allow(dead_code)]
    Bluetooth,
    BluetoothDevice {
        kind: BluetoothDeviceKind,
        charging: bool,
    },
    BluetoothOff,
    Battery(u8),
    BatteryCharging,
    BatteryFull,
    Volume(u8),
    VolumeMuted,
    Headphones,
    Speaker,
    Brightness,
    KeyboardLight,
    PowerPerformance,
    PowerBalanced,
    PowerSaver,
    Thermometer,
    Ram,
    Storage,
    Usb,
    Monitor,
    Clipboard,
    ClipboardSecret,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressStyle {
    Smooth,
    Snake,
    Segments { active: u8, total: u8 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum StatusBody {
    Detail {
        text: String,
        right_tag: Option<(String, StatusAccent)>,
    },
    Progress {
        right_value: String,
        fraction: f64,
        style: ProgressStyle,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusPill {
    pub key: StatusKey,
    pub priority: StatusPriority,
    pub icon: StatusIcon,
    pub accent: StatusAccent,
    /// Optional subtle shell rim tint strength (`0.0..=1.0`).
    pub rim_tint: f64,
    pub title: String,
    pub body: StatusBody,
    /// `None` means sticky until explicitly cleared via [`StatusController::clear`].
    pub duration: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerProfile {
    Performance,
    Balanced,
    PowerSaver,
}

impl PowerProfile {
    /// Canonical left-to-right display order (lowest power -> highest performance).
    pub const ALL: [Self; 3] = [Self::PowerSaver, Self::Balanced, Self::Performance];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "performance" => Some(Self::Performance),
            "balanced" | "balanced-performance" => Some(Self::Balanced),
            "power-saver" | "low-power" | "quiet" => Some(Self::PowerSaver),
            _ => None,
        }
    }

    pub fn dbus_name(self) -> &'static str {
        match self {
            Self::PowerSaver => "power-saver",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    pub fn asus_name(self) -> &'static str {
        match self {
            Self::PowerSaver => "Quiet",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PowerSaver => "Power Saver",
            Self::Balanced => "Balanced",
            Self::Performance => "Performance",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPreview {
    Text(String),
    Image(String),
    Files(String),
    Secret,
}

// =========================================================================
// Pill Builders (exact match to approved compact-pill specs)
// =========================================================================

pub fn pill_volume(percent: u16, muted: bool, sink_label: &str) -> StatusPill {
    let short = shorten_label(sink_label, 18);
    if muted {
        let detail = if short.is_empty() {
            String::from("Output muted")
        } else {
            format!("{short} · Output")
        };
        StatusPill {
            key: StatusKey::Volume,
            priority: StatusPriority::Osd,
            icon: StatusIcon::VolumeMuted,
            accent: StatusAccent::Warning,
            rim_tint: 0.22,
            title: String::from("Audio Muted"),
            body: StatusBody::Detail {
                text: detail,
                right_tag: None,
            },
            duration: Some(Duration::from_millis(2_200)),
        }
    } else {
        let title = if short.is_empty() {
            String::from("Volume")
        } else {
            format!("Volume · {short}")
        };
        let boosted = percent > 100;
        let clamped_u8 = percent.min(100) as u8;
        StatusPill {
            key: StatusKey::Volume,
            priority: StatusPriority::Osd,
            icon: StatusIcon::Volume(clamped_u8),
            accent: if boosted {
                StatusAccent::Warning
            } else {
                StatusAccent::Action
            },
            rim_tint: if boosted { 0.18 } else { 0.0 },
            title,
            body: StatusBody::Progress {
                right_value: format!("{percent}%"),
                fraction: (f64::from(percent) / 100.0).clamp(0.0, 1.0),
                style: ProgressStyle::Smooth,
            },
            duration: Some(Duration::from_millis(1_800)),
        }
    }
}

pub fn pill_audio_output(device_name: &str, is_headphones: bool) -> StatusPill {
    StatusPill {
        key: StatusKey::AudioOutput,
        priority: StatusPriority::Event,
        icon: if is_headphones {
            StatusIcon::Headphones
        } else {
            StatusIcon::Speaker
        },
        accent: StatusAccent::Action,
        rim_tint: 0.0,
        title: String::from("Audio Output"),
        body: StatusBody::Detail {
            text: device_name.to_owned(),
            right_tag: None,
        },
        duration: Some(Duration::from_millis(2_800)),
    }
}

pub fn pill_brightness(percent: u8) -> StatusPill {
    let pct = percent.min(100);
    StatusPill {
        key: StatusKey::Brightness,
        priority: StatusPriority::Osd,
        icon: StatusIcon::Brightness,
        accent: StatusAccent::Action,
        rim_tint: 0.0,
        title: String::from("Brightness"),
        body: StatusBody::Progress {
            right_value: format!("{pct}%"),
            fraction: f64::from(pct) / 100.0,
            style: ProgressStyle::Smooth,
        },
        duration: Some(Duration::from_millis(1_800)),
    }
}

pub fn pill_keyboard_brightness(current: u32, max: u32) -> StatusPill {
    let max = max.max(1);
    let cur = current.min(max);
    let (right_value, style) = if max <= 5 {
        let label = if cur == 0 {
            String::from("Off")
        } else {
            format!("{cur} / {max}")
        };
        (
            label,
            ProgressStyle::Segments {
                active: cur as u8,
                total: max as u8,
            },
        )
    } else {
        let pct = ((u64::from(cur) * 100 + u64::from(max) / 2) / u64::from(max)).min(100);
        (format!("{pct}%"), ProgressStyle::Smooth)
    };
    StatusPill {
        key: StatusKey::KeyboardBrightness,
        priority: StatusPriority::Osd,
        icon: StatusIcon::KeyboardLight,
        accent: StatusAccent::Action,
        rim_tint: 0.0,
        title: String::from("Keyboard Light"),
        body: StatusBody::Progress {
            right_value,
            fraction: (f64::from(cur) / f64::from(max)).clamp(0.0, 1.0),
            style,
        },
        duration: Some(Duration::from_millis(1_800)),
    }
}

pub fn pill_power_profile(profile: PowerProfile) -> StatusPill {
    match profile {
        PowerProfile::Performance => StatusPill {
            key: StatusKey::PowerProfile,
            priority: StatusPriority::Event,
            icon: StatusIcon::PowerPerformance,
            accent: StatusAccent::Action,
            rim_tint: 0.0,
            title: String::from("Performance"),
            body: StatusBody::Detail {
                text: String::from("Power profile active"),
                right_tag: None,
            },
            duration: Some(Duration::from_millis(2_600)),
        },
        PowerProfile::Balanced => StatusPill {
            key: StatusKey::PowerProfile,
            priority: StatusPriority::Event,
            icon: StatusIcon::PowerBalanced,
            accent: StatusAccent::Action,
            rim_tint: 0.0,
            title: String::from("Balanced"),
            body: StatusBody::Detail {
                text: String::from("Standard power profile"),
                right_tag: None,
            },
            duration: Some(Duration::from_millis(2_600)),
        },
        PowerProfile::PowerSaver => StatusPill {
            key: StatusKey::PowerProfile,
            priority: StatusPriority::Event,
            icon: StatusIcon::PowerSaver,
            accent: StatusAccent::Action,
            rim_tint: 0.0,
            title: String::from("Power Saver"),
            body: StatusBody::Detail {
                text: String::from("Extended battery mode"),
                right_tag: None,
            },
            duration: Some(Duration::from_millis(2_600)),
        },
    }
}

pub fn pill_usb(mounted: bool, label: &str, size_hint: Option<&str>) -> StatusPill {
    let detail = if mounted {
        match size_hint {
            Some(sz) if !sz.is_empty() => format!("{label} · {sz}"),
            _ => label.to_owned(),
        }
    } else {
        format!("Safe to remove · {label}")
    };
    StatusPill {
        key: StatusKey::Usb,
        priority: StatusPriority::Event,
        icon: StatusIcon::Usb,
        accent: StatusAccent::Action,
        rim_tint: 0.0,
        title: String::from(if mounted { "USB Mounted" } else { "USB Ejected" }),
        body: StatusBody::Detail {
            text: detail,
            right_tag: None,
        },
        duration: Some(Duration::from_millis(3_400)),
    }
}

pub fn pill_monitor(added: bool, info: &MonitorInfo) -> StatusPill {
    StatusPill {
        key: StatusKey::Monitor,
        priority: StatusPriority::Event,
        icon: StatusIcon::Monitor,
        accent: if added {
            StatusAccent::Action
        } else {
            StatusAccent::Warning
        },
        rim_tint: if added { 0.0 } else { 0.20 },
        title: String::from(if added {
            "Display Connected"
        } else {
            "Display Disconnected"
        }),
        body: StatusBody::Detail {
            text: if added {
                info.detail()
            } else {
                info.label.clone()
            },
            right_tag: None,
        },
        duration: Some(Duration::from_millis(3_400)),
    }
}

pub fn pill_clipboard(preview: ClipboardPreview) -> StatusPill {
    match preview {
        ClipboardPreview::Secret => StatusPill {
            key: StatusKey::Clipboard,
            priority: StatusPriority::Event,
            icon: StatusIcon::ClipboardSecret,
            accent: StatusAccent::Action,
            rim_tint: 0.0,
            title: String::from("Secret Copied"),
            body: StatusBody::Detail {
                text: String::from("Hidden from preview"),
                right_tag: None,
            },
            duration: Some(Duration::from_millis(1_800)),
        },
        ClipboardPreview::Text(text)
        | ClipboardPreview::Image(text)
        | ClipboardPreview::Files(text) => StatusPill {
            key: StatusKey::Clipboard,
            priority: StatusPriority::Event,
            icon: StatusIcon::Clipboard,
            accent: StatusAccent::Action,
            rim_tint: 0.0,
            title: String::from("Copied to Clipboard"),
            body: StatusBody::Detail {
                text,
                right_tag: None,
            },
            duration: Some(Duration::from_millis(1_800)),
        },
    }
}

fn shorten_label(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out = out.trim_end().to_owned();
    out.push('…');
    out
}

// =========================================================================
// Priority & Expiry Controller
// =========================================================================

struct StatusEntry {
    pill: StatusPill,
    updated_at: Instant,
    expires_at: Option<Instant>,
}

#[derive(Default)]
pub struct StatusController {
    entries: Vec<StatusEntry>,
}

impl StatusController {
    pub fn push(&mut self, pill: StatusPill, now: Instant) {
        self.prune_expired(now);
        let expires_at = pill.duration.map(|d| now + d);
        if let Some(existing) = self.entries.iter_mut().find(|e| e.pill.key == pill.key) {
            existing.pill = pill;
            existing.updated_at = now;
            existing.expires_at = expires_at;
        } else {
            self.entries.push(StatusEntry {
                pill,
                updated_at: now,
                expires_at,
            });
        }
    }

    pub fn clear(&mut self, key: StatusKey) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.pill.key != key);
        self.entries.len() != before
    }

    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|e| e.expires_at.is_none_or(|exp| exp > now));
        self.entries.len() != before
    }

    pub fn active(&self, now: Instant) -> Option<&StatusPill> {
        self.entries
            .iter()
            .filter(|e| e.expires_at.is_none_or(|exp| exp > now))
            .max_by(|a, b| {
                a.pill
                    .priority
                    .cmp(&b.pill.priority)
                    .then_with(|| a.updated_at.cmp(&b.updated_at))
            })
            .map(|e| &e.pill)
    }

    pub fn next_expiry(&self, now: Instant) -> Option<Instant> {
        self.entries
            .iter()
            .filter_map(|e| e.expires_at)
            .filter(|&exp| exp > now)
            .min()
    }
}

// =========================================================================
// System Snapshot Diff Tracker (#1, #2, #3, #4, #15)
// =========================================================================

const LOW_BATTERY_PCT: u8 = 20;
const LOW_BATTERY_RESET_PCT: u8 = 25;
const CRITICAL_BATTERY_PCT: u8 = 10;

const THERMAL_HIGH_C: u8 = 90;
const THERMAL_RESET_C: u8 = 82;
const RAM_HIGH_PCT: u8 = 90;
const RAM_RESET_PCT: u8 = 82;
const STORAGE_HIGH_PCT: u8 = 95;
const STORAGE_RESET_PCT: u8 = 90;
const SPIKE_COOLDOWN: Duration = Duration::from_secs(180);

#[derive(Default)]
pub struct SystemDelta {
    pub push: Vec<StatusPill>,
    pub clear: Vec<StatusKey>,
}

pub struct SystemEventTracker {
    seeded: bool,
    wifi: WifiStatus,
    bluetooth: BluetoothStatus,
    battery: BatteryStatus,
    low_battery_warned: bool,
    critical_active: bool,
    last_charging_pulse: Option<Instant>,
    last_bt_connect: Option<(String, Instant)>,
    bt_low_battery_warned: HashSet<String>,
    temp_streak: u8,
    temp_armed: bool,
    last_temp_alert: Option<Instant>,
    ram_streak: u8,
    ram_armed: bool,
    last_ram_alert: Option<Instant>,
    storage_armed: bool,
}

impl Default for SystemEventTracker {
    fn default() -> Self {
        Self {
            seeded: false,
            wifi: WifiStatus::default(),
            bluetooth: BluetoothStatus::default(),
            battery: BatteryStatus::default(),
            low_battery_warned: false,
            critical_active: false,
            last_charging_pulse: None,
            last_bt_connect: None,
            bt_low_battery_warned: HashSet::new(),
            temp_streak: 0,
            temp_armed: true,
            last_temp_alert: None,
            ram_streak: 0,
            ram_armed: true,
            last_ram_alert: None,
            storage_armed: true,
        }
    }
}

impl SystemEventTracker {
    /// Record startup state without firing transient boot spam.
    /// Still surfaces sticky critical battery if we boot at <=10% discharging.
    pub fn seed(&mut self, snapshot: &SystemSnapshot) -> SystemDelta {
        self.seeded = true;
        self.wifi = snapshot.wifi.clone();
        self.bluetooth = snapshot.bluetooth.clone();
        self.battery = snapshot.battery.clone();
        self.low_battery_warned = snapshot.battery.present
            && snapshot.battery.kind == BatteryKind::Discharging
            && snapshot.battery.percent <= LOW_BATTERY_PCT;
        self.bt_low_battery_warned.clear();
        for dev in &snapshot.bluetooth.devices {
            if is_bt_low_battery(dev.battery, dev.charging) {
                self.bt_low_battery_warned.insert(dev.mac.clone());
            }
        }

        let mut delta = SystemDelta::default();
        if snapshot.battery.present
            && snapshot.battery.kind == BatteryKind::Discharging
            && snapshot.battery.percent <= CRITICAL_BATTERY_PCT
        {
            self.critical_active = true;
            delta.push.push(build_critical_battery_pill(&snapshot.battery));
        }
        delta
    }

    pub fn update(&mut self, next: &SystemSnapshot, now: Instant) -> SystemDelta {
        if !self.seeded {
            return self.seed(next);
        }
        let mut delta = SystemDelta::default();
        self.diff_wifi(&next.wifi, &mut delta);
        self.diff_bluetooth(&next.bluetooth, now, &mut delta);
        self.diff_battery(&next.battery, now, &mut delta);
        self.diff_resources(next, now, &mut delta);

        self.wifi = next.wifi.clone();
        self.bluetooth = next.bluetooth.clone();
        self.battery = next.battery.clone();
        delta
    }

    fn diff_wifi(&self, next: &WifiStatus, delta: &mut SystemDelta) {
        let prev = &self.wifi;
        if next.connected && (!prev.connected || next.detail != prev.detail || next.wired != prev.wired) {
            let (title, icon) = if next.wired {
                ("Ethernet Connected", StatusIcon::Ethernet)
            } else {
                ("Connected to Wi-Fi", StatusIcon::Wifi)
            };
            delta.push.push(StatusPill {
                key: StatusKey::Wifi,
                priority: StatusPriority::Event,
                icon,
                accent: StatusAccent::Action,
                rim_tint: 0.0,
                title: String::from(title),
                body: StatusBody::Detail {
                    text: next.detail.clone(),
                    right_tag: None,
                },
                duration: Some(Duration::from_secs(3)),
            });
        } else if prev.connected && !next.connected {
            let title = if prev.wired {
                "Ethernet Disconnected"
            } else {
                "Wi-Fi Disconnected"
            };
            let detail = if !next.enabled && !prev.wired {
                "Wi-Fi turned off"
            } else {
                "Connection lost"
            };
            delta.push.push(StatusPill {
                key: StatusKey::Wifi,
                priority: StatusPriority::Event,
                icon: StatusIcon::WifiOff,
                accent: StatusAccent::Warning,
                rim_tint: 0.25,
                title: String::from(title),
                body: StatusBody::Detail {
                    text: String::from(detail),
                    right_tag: None,
                },
                duration: Some(Duration::from_millis(3_500)),
            });
        }
    }

    fn diff_bluetooth(&mut self, next: &BluetoothStatus, now: Instant, delta: &mut SystemDelta) {
        let prev = &self.bluetooth;

        // Maintain low-battery hysteresis resets across all currently connected devices.
        for dev in &next.devices {
            if dev.charging || dev.battery.is_some_and(|pct| pct >= LOW_BATTERY_RESET_PCT) {
                self.bt_low_battery_warned.remove(&dev.mac);
            }
        }

        // 1. Newly connected device(s) — silent while connecting; fires once connected.
        for dev in &next.devices {
            let was_connected = prev.devices.iter().any(|p| p.mac == dev.mac);
            if !was_connected {
                self.last_bt_connect = Some((dev.mac.clone(), now));
                if is_bt_low_battery(dev.battery, dev.charging) {
                    self.bt_low_battery_warned.insert(dev.mac.clone());
                } else {
                    self.bt_low_battery_warned.remove(&dev.mac);
                }
                let dur = if is_bt_low_battery(dev.battery, dev.charging) {
                    Duration::from_secs(4)
                } else {
                    Duration::from_millis(3_500)
                };
                delta.push.push(build_bluetooth_pill(dev, dur));
                return;
            }
        }

        // 2. Late battery report shortly after connect (BlueZ often populates Battery1 0.5-1.5s later).
        if let Some((ref mac, connected_at)) = self.last_bt_connect
            && now.saturating_duration_since(connected_at) <= Duration::from_secs(4)
            && let Some(dev) = next.devices.iter().find(|d| &d.mac == mac)
            && let Some(old) = prev.devices.iter().find(|d| &d.mac == mac)
            && old.battery.is_none()
            && dev.battery.is_some()
        {
            if is_bt_low_battery(dev.battery, dev.charging) {
                self.bt_low_battery_warned.insert(dev.mac.clone());
            }
            delta
                .push
                .push(build_bluetooth_pill(dev, Duration::from_millis(3_000)));
            return;
        }

        // 3. Battery state transitions on already-connected devices (charging, discharging, low battery).
        for dev in &next.devices {
            let Some(old) = prev.devices.iter().find(|p| p.mac == dev.mac) else {
                continue;
            };
            let Some(pct) = dev.battery else {
                continue;
            };

            // Started charging
            if !old.charging && dev.charging {
                self.bt_low_battery_warned.remove(&dev.mac);
                delta
                    .push
                    .push(build_bluetooth_pill(dev, Duration::from_millis(3_500)));
                return;
            }

            // Stopped charging / switched to discharging
            if old.charging && !dev.charging {
                if pct <= LOW_BATTERY_PCT {
                    self.bt_low_battery_warned.insert(dev.mac.clone());
                }
                let dur = if pct <= LOW_BATTERY_PCT {
                    Duration::from_secs(4)
                } else {
                    Duration::from_millis(3_500)
                };
                delta.push.push(build_bluetooth_pill(dev, dur));
                return;
            }

            // Crossed into low battery (<= 20%) while discharging
            if !dev.charging
                && pct <= LOW_BATTERY_PCT
                && !self.bt_low_battery_warned.contains(&dev.mac)
            {
                self.bt_low_battery_warned.insert(dev.mac.clone());
                delta
                    .push
                    .push(build_bluetooth_pill(dev, Duration::from_secs(4)));
                return;
            }
        }

        // 4. Disconnected device(s)
        for old in &prev.devices {
            if !next.devices.iter().any(|n| n.mac == old.mac) {
                self.bt_low_battery_warned.remove(&old.mac);
                if self
                    .last_bt_connect
                    .as_ref()
                    .is_some_and(|(m, _)| m == &old.mac)
                {
                    self.last_bt_connect = None;
                }
                delta.push.push(StatusPill {
                    key: StatusKey::Bluetooth,
                    priority: StatusPriority::Event,
                    icon: StatusIcon::BluetoothOff,
                    accent: StatusAccent::Warning,
                    rim_tint: 0.20,
                    title: old.name.clone(),
                    body: StatusBody::Detail {
                        text: String::from("Disconnected"),
                        right_tag: None,
                    },
                    duration: Some(Duration::from_secs(3)),
                });
                return;
            }
        }
    }

    fn diff_battery(&mut self, next: &BatteryStatus, now: Instant, delta: &mut SystemDelta) {
        if !next.present {
            if self.critical_active {
                self.critical_active = false;
                delta.clear.push(StatusKey::CriticalBattery);
            }
            return;
        }

        let prev = &self.battery;

        // Plugged in / started charging
        if prev.kind != BatteryKind::Charging && next.kind == BatteryKind::Charging {
            self.low_battery_warned = false;
            if self.critical_active {
                self.critical_active = false;
                delta.clear.push(StatusKey::CriticalBattery);
            }
            delta.clear.push(StatusKey::LowBattery);
            self.last_charging_pulse = Some(now);
            delta.push.push(build_charging_pill(next));
            return;
        }

        // Update Charging pill in place if ETA/percent settles within the initial 3.5s window.
        if prev.kind == BatteryKind::Charging
            && next.kind == BatteryKind::Charging
            && self
                .last_charging_pulse
                .is_some_and(|ts| now.saturating_duration_since(ts) <= Duration::from_millis(3_500))
            && (prev.eta != next.eta || prev.percent != next.percent)
        {
            delta.push.push(build_charging_pill(next));
        }

        // Finished charging (reached Full / 100%)
        if prev.kind == BatteryKind::Charging
            && (next.kind == BatteryKind::Full || (next.kind == BatteryKind::NotCharging && next.percent >= 99))
        {
            self.last_charging_pulse = None;
            delta.clear.push(StatusKey::Charging);
            delta.push.push(StatusPill {
                key: StatusKey::BatteryFull,
                priority: StatusPriority::Event,
                icon: StatusIcon::BatteryFull,
                accent: StatusAccent::Action,
                rim_tint: 0.18,
                title: String::from("Battery Full"),
                body: StatusBody::Detail {
                    text: String::from("Plugged in · Ready"),
                    right_tag: Some((String::from("100%"), StatusAccent::Action)),
                },
                duration: Some(Duration::from_millis(3_500)),
            });
            return;
        }

        // Unplugged while charging pulse was visible
        if prev.kind == BatteryKind::Charging && next.kind == BatteryKind::Discharging {
            self.last_charging_pulse = None;
            delta.clear.push(StatusKey::Charging);
        }

        // Discharging low & critical alerts
        if next.kind == BatteryKind::Discharging {
            if next.percent <= CRITICAL_BATTERY_PCT {
                let changed = !self.critical_active || prev.percent != next.percent;
                self.critical_active = true;
                self.low_battery_warned = true;
                if changed {
                    delta.push.push(build_critical_battery_pill(next));
                }
            } else {
                if self.critical_active {
                    self.critical_active = false;
                    delta.clear.push(StatusKey::CriticalBattery);
                }
                if next.percent <= LOW_BATTERY_PCT && !self.low_battery_warned {
                    self.low_battery_warned = true;
                    let title = match &next.eta {
                        Some(eta) => format!("Low Battery · {eta}"),
                        None => String::from("Low Battery"),
                    };
                    delta.push.push(StatusPill {
                        key: StatusKey::LowBattery,
                        priority: StatusPriority::Event,
                        icon: StatusIcon::Battery(next.percent),
                        accent: StatusAccent::Warning,
                        rim_tint: 0.25,
                        title,
                        body: StatusBody::Progress {
                            right_value: format!("{}%", next.percent),
                            fraction: f64::from(next.percent) / 100.0,
                            style: ProgressStyle::Smooth,
                        },
                        duration: Some(Duration::from_secs(5)),
                    });
                } else if next.percent >= LOW_BATTERY_RESET_PCT {
                    self.low_battery_warned = false;
                }
            }
        } else {
            if self.critical_active {
                self.critical_active = false;
                delta.clear.push(StatusKey::CriticalBattery);
            }
            if next.percent >= LOW_BATTERY_RESET_PCT {
                self.low_battery_warned = false;
            }
        }
    }

    fn diff_resources(&mut self, next: &SystemSnapshot, now: Instant, delta: &mut SystemDelta) {
        let res = next.resources;

        // CPU temperature sustained spike
        if let Some(temp) = res.cpu_temp_c {
            if temp >= THERMAL_HIGH_C {
                self.temp_streak = self.temp_streak.saturating_add(1);
                let cooled_off = self
                    .last_temp_alert
                    .is_none_or(|ts| now.saturating_duration_since(ts) >= SPIKE_COOLDOWN);
                if self.temp_streak >= 2 && (self.temp_armed || cooled_off) {
                    self.temp_armed = false;
                    self.last_temp_alert = Some(now);
                    let detail = match res.cpu_percent {
                        Some(load) => format!("Throttling risk · {load}% load"),
                        None => String::from("High processor temperature"),
                    };
                    delta.push.push(StatusPill {
                        key: StatusKey::Thermal,
                        priority: StatusPriority::Event,
                        icon: StatusIcon::Thermometer,
                        accent: StatusAccent::Warning,
                        rim_tint: 0.38,
                        title: String::from("High CPU Temp"),
                        body: StatusBody::Detail {
                            text: detail,
                            right_tag: Some((format!("{temp}°C"), StatusAccent::Warning)),
                        },
                        duration: Some(Duration::from_secs(5)),
                    });
                }
            } else {
                self.temp_streak = 0;
                if temp <= THERMAL_RESET_C {
                    self.temp_armed = true;
                }
            }
        }

        // Memory pressure sustained spike
        if let Some(ram) = res.ram_percent {
            if ram >= RAM_HIGH_PCT {
                self.ram_streak = self.ram_streak.saturating_add(1);
                let cooled_off = self
                    .last_ram_alert
                    .is_none_or(|ts| now.saturating_duration_since(ts) >= SPIKE_COOLDOWN);
                if self.ram_streak >= 2 && (self.ram_armed || cooled_off) {
                    self.ram_armed = false;
                    self.last_ram_alert = Some(now);
                    delta.push.push(StatusPill {
                        key: StatusKey::MemoryPressure,
                        priority: StatusPriority::Event,
                        icon: StatusIcon::Ram,
                        accent: StatusAccent::Warning,
                        rim_tint: 0.38,
                        title: String::from("Memory Pressure"),
                        body: StatusBody::Progress {
                            right_value: format!("{ram}%"),
                            fraction: f64::from(ram.min(100)) / 100.0,
                            style: ProgressStyle::Smooth,
                        },
                        duration: Some(Duration::from_secs(5)),
                    });
                }
            } else {
                self.ram_streak = 0;
                if ram <= RAM_RESET_PCT {
                    self.ram_armed = true;
                }
            }
        }

        // Storage nearly full
        if let Some(storage) = res.storage_percent {
            if storage >= STORAGE_HIGH_PCT && self.storage_armed {
                self.storage_armed = false;
                delta.push.push(StatusPill {
                    key: StatusKey::StoragePressure,
                    priority: StatusPriority::Event,
                    icon: StatusIcon::Storage,
                    accent: StatusAccent::Warning,
                    rim_tint: 0.35,
                    title: String::from("Storage Almost Full"),
                    body: StatusBody::Progress {
                        right_value: format!("{storage}%"),
                        fraction: f64::from(storage.min(100)) / 100.0,
                        style: ProgressStyle::Smooth,
                    },
                    duration: Some(Duration::from_secs(5)),
                });
            } else if storage <= STORAGE_RESET_PCT {
                self.storage_armed = true;
            }
        }
    }
}

pub fn build_bluetooth_pill(dev: &BluetoothDevice, duration: Duration) -> StatusPill {
    let charging = dev.charging && dev.battery.is_some();
    let icon = StatusIcon::BluetoothDevice {
        kind: dev.kind,
        charging,
    };
    if let Some(pct) = dev.battery {
        let pct = pct.min(100);
        let (title, accent, rim_tint, style) = if charging {
            (
                format!("{} · Charging", dev.name),
                StatusAccent::Charging,
                0.22,
                ProgressStyle::Snake,
            )
        } else if pct <= LOW_BATTERY_PCT {
            (
                dev.name.clone(),
                StatusAccent::LowBattery,
                0.26,
                ProgressStyle::Smooth,
            )
        } else {
            (
                dev.name.clone(),
                StatusAccent::Action,
                0.0,
                ProgressStyle::Smooth,
            )
        };
        StatusPill {
            key: StatusKey::Bluetooth,
            priority: StatusPriority::Event,
            icon,
            accent,
            rim_tint,
            title,
            body: StatusBody::Progress {
                right_value: format!("{pct}%"),
                fraction: f64::from(pct) / 100.0,
                style,
            },
            duration: Some(duration),
        }
    } else {
        StatusPill {
            key: StatusKey::Bluetooth,
            priority: StatusPriority::Event,
            icon,
            accent: StatusAccent::Action,
            rim_tint: 0.0,
            title: dev.name.clone(),
            body: StatusBody::Detail {
                text: String::from("Bluetooth connected"),
                right_tag: None,
            },
            duration: Some(duration),
        }
    }
}

fn build_charging_pill(battery: &BatteryStatus) -> StatusPill {
    let title = match &battery.eta {
        Some(eta) => format!("Charging · {eta}"),
        None => String::from("Charging"),
    };
    StatusPill {
        key: StatusKey::Charging,
        priority: StatusPriority::Event,
        icon: StatusIcon::BatteryCharging,
        accent: StatusAccent::Action,
        rim_tint: 0.18,
        title,
        body: StatusBody::Progress {
            right_value: format!("{}%", battery.percent),
            fraction: f64::from(battery.percent.min(100)) / 100.0,
            style: ProgressStyle::Snake,
        },
        duration: Some(Duration::from_millis(3_500)),
    }
}

fn build_critical_battery_pill(battery: &BatteryStatus) -> StatusPill {
    StatusPill {
        key: StatusKey::CriticalBattery,
        priority: StatusPriority::Critical,
        icon: StatusIcon::Battery(battery.percent),
        accent: StatusAccent::Warning,
        rim_tint: 0.45,
        title: String::from("Critical Battery"),
        body: StatusBody::Detail {
            text: String::from("Plug in charger now"),
            right_tag: Some((format!("{}%", battery.percent), StatusAccent::Warning)),
        },
        duration: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::{BluetoothDevice, ResourceUsage};

    #[test]
    fn priority_controller_orders_critical_over_osd_over_event_and_expires() {
        let mut ctrl = StatusController::default();
        let t0 = Instant::now();

        ctrl.push(pill_audio_output("Speakers", false), t0);
        assert_eq!(ctrl.active(t0).unwrap().key, StatusKey::AudioOutput);

        ctrl.push(pill_volume(64, false, "Speakers"), t0 + Duration::from_millis(100));
        assert_eq!(ctrl.active(t0 + Duration::from_millis(200)).unwrap().key, StatusKey::Volume);

        // Critical battery overrides Volume OSD
        let crit = build_critical_battery_pill(&BatteryStatus {
            present: true,
            percent: 7,
            kind: BatteryKind::Discharging,
            detail: String::from("10m left"),
            eta: Some(String::from("10m")),
        });
        ctrl.push(crit, t0 + Duration::from_millis(300));
        assert_eq!(
            ctrl.active(t0 + Duration::from_millis(400)).unwrap().key,
            StatusKey::CriticalBattery
        );

        // Clearing critical battery falls back cleanly to active OSD, then Event, then None
        ctrl.clear(StatusKey::CriticalBattery);
        assert_eq!(
            ctrl.active(t0 + Duration::from_millis(400)).unwrap().key,
            StatusKey::Volume
        );
        assert_eq!(
            ctrl.active(t0 + Duration::from_millis(2_100)).unwrap().key,
            StatusKey::AudioOutput
        );
        assert!(ctrl.active(t0 + Duration::from_secs(5)).is_none());
    }

    #[test]
    fn tracker_emits_wifi_bt_battery_and_thermal_transitions_without_boot_spam() {
        let t0 = Instant::now();
        let mut snap = SystemSnapshot::demo();
        let mut tracker = SystemEventTracker::default();

        // Seed suppresses startup spam.
        let seed_delta = tracker.seed(&snap);
        assert!(seed_delta.push.is_empty());

        // Wi-Fi disconnect -> reconnect
        snap.wifi.connected = false;
        snap.wifi.detail = String::from("Disconnected");
        let d = tracker.update(&snap, t0 + Duration::from_secs(1));
        assert_eq!(d.push.len(), 1);
        assert_eq!(d.push[0].key, StatusKey::Wifi);
        assert_eq!(d.push[0].icon, StatusIcon::WifiOff);

        snap.wifi.connected = true;
        snap.wifi.detail = String::from("Cafe-5G · 5 GHz");
        let d = tracker.update(&snap, t0 + Duration::from_secs(2));
        assert_eq!(d.push[0].title, "Connected to Wi-Fi");

        // Bluetooth second device connects, then disconnects
        snap.bluetooth.devices.push(BluetoothDevice {
            mac: String::from("AA:BB:CC:DD:EE:FF"),
            name: String::from("Keychron K2"),
            kind: BluetoothDeviceKind::Keyboard,
            battery: Some(74),
            charging: false,
        });
        let d = tracker.update(&snap, t0 + Duration::from_secs(3));
        assert_eq!(d.push[0].key, StatusKey::Bluetooth);
        assert_eq!(d.push[0].title, "Keychron K2");
        assert_eq!(
            d.push[0].icon,
            StatusIcon::BluetoothDevice {
                kind: BluetoothDeviceKind::Keyboard,
                charging: false
            }
        );
        assert!(matches!(
            d.push[0].body,
            StatusBody::Progress {
                style: ProgressStyle::Smooth,
                ..
            }
        ));

        snap.bluetooth.devices.pop();
        let d = tracker.update(&snap, t0 + Duration::from_secs(4));
        assert_eq!(d.push[0].icon, StatusIcon::BluetoothOff);
        assert_eq!(d.push[0].title, "Keychron K2");

        // Battery drops to 18% (Low), then 8% (Critical sticky), then plugged in (Charging clears Critical)
        snap.battery.percent = 18;
        snap.battery.eta = Some(String::from("28m"));
        let d = tracker.update(&snap, t0 + Duration::from_secs(5));
        assert_eq!(d.push[0].key, StatusKey::LowBattery);

        snap.battery.percent = 8;
        let d = tracker.update(&snap, t0 + Duration::from_secs(6));
        assert_eq!(d.push[0].key, StatusKey::CriticalBattery);
        assert!(d.push[0].duration.is_none());

        snap.battery.kind = BatteryKind::Charging;
        snap.battery.eta = Some(String::from("42m"));
        let d = tracker.update(&snap, t0 + Duration::from_secs(7));
        assert!(d.clear.contains(&StatusKey::CriticalBattery));
        assert_eq!(d.push[0].key, StatusKey::Charging);

        // Thermal needs 2 consecutive hot samples (ignores single spike)
        snap.resources = ResourceUsage {
            cpu_percent: Some(95),
            ram_percent: Some(50),
            storage_percent: Some(50),
            cpu_temp_c: Some(92),
            ..ResourceUsage::default()
        };
        let d1 = tracker.update(&snap, t0 + Duration::from_secs(8));
        assert!(d1.push.is_empty());
        let d2 = tracker.update(&snap, t0 + Duration::from_secs(13));
        assert_eq!(d2.push.len(), 1);
        assert_eq!(d2.push[0].key, StatusKey::Thermal);
    }

    #[test]
    fn bluetooth_emits_on_connect_and_battery_state_changes_with_hysteresis() {
        let t0 = Instant::now();
        let mut snap = SystemSnapshot::demo();
        snap.bluetooth.devices.clear();
        snap.bluetooth.connected = false;
        let mut tracker = SystemEventTracker::default();
        assert!(tracker.seed(&snap).push.is_empty());

        // 1. Connect without battery -> Detail pill (no progress bar)
        snap.bluetooth.connected = true;
        snap.bluetooth.devices.push(BluetoothDevice {
            mac: String::from("11:22:33:44:55:66"),
            name: String::from("JBL Flip 6"),
            kind: BluetoothDeviceKind::Speaker,
            battery: None,
            charging: false,
        });
        let d = tracker.update(&snap, t0 + Duration::from_secs(1));
        assert_eq!(d.push.len(), 1);
        assert!(matches!(
            d.push[0].body,
            StatusBody::Detail {
                right_tag: None,
                ..
            }
        ));
        assert_eq!(
            d.push[0].icon,
            StatusIcon::BluetoothDevice {
                kind: BluetoothDeviceKind::Speaker,
                charging: false
            }
        );

        // 2. Connect controller with battery -> Smooth bar in theme accent
        snap.bluetooth.devices.push(BluetoothDevice {
            mac: String::from("AA:BB:CC:DD:EE:FF"),
            name: String::from("DualSense"),
            kind: BluetoothDeviceKind::Controller,
            battery: Some(64),
            charging: false,
        });
        let d = tracker.update(&snap, t0 + Duration::from_secs(2));
        assert_eq!(d.push.len(), 1);
        assert_eq!(d.push[0].accent, StatusAccent::Action);
        assert!(matches!(
            d.push[0].body,
            StatusBody::Progress {
                style: ProgressStyle::Smooth,
                ..
            }
        ));

        // 3. Plugged in to charge while connected -> SnakeBar + Charging color
        snap.bluetooth.devices[1].charging = true;
        let d = tracker.update(&snap, t0 + Duration::from_secs(10));
        assert_eq!(d.push.len(), 1);
        assert_eq!(d.push[0].accent, StatusAccent::Charging);
        assert_eq!(d.push[0].title, "DualSense · Charging");
        assert_eq!(
            d.push[0].icon,
            StatusIcon::BluetoothDevice {
                kind: BluetoothDeviceKind::Controller,
                charging: true
            }
        );
        assert!(matches!(
            d.push[0].body,
            StatusBody::Progress {
                style: ProgressStyle::Snake,
                ..
            }
        ));

        // 4. Unplugged -> Discharging pill with normal smooth bar
        snap.bluetooth.devices[1].charging = false;
        let d = tracker.update(&snap, t0 + Duration::from_secs(20));
        assert_eq!(d.push.len(), 1);
        assert_eq!(d.push[0].accent, StatusAccent::Action);
        assert_eq!(d.push[0].title, "DualSense");
        assert!(matches!(
            d.push[0].body,
            StatusBody::Progress {
                style: ProgressStyle::Smooth,
                ..
            }
        ));

        // 5. Normal battery drain (64% -> 40%) stays quiet
        snap.bluetooth.devices[1].battery = Some(40);
        assert!(tracker.update(&snap, t0 + Duration::from_secs(30)).push.is_empty());

        // 6. Crosses into low battery (<= 20%) -> LowBattery smooth bar
        snap.bluetooth.devices[1].battery = Some(19);
        let d = tracker.update(&snap, t0 + Duration::from_secs(40));
        assert_eq!(d.push.len(), 1);
        assert_eq!(d.push[0].accent, StatusAccent::LowBattery);

        // 7. Sensor jitter 19 -> 21 -> 18 does NOT spam
        snap.bluetooth.devices[1].battery = Some(21);
        assert!(tracker.update(&snap, t0 + Duration::from_secs(50)).push.is_empty());
        snap.bluetooth.devices[1].battery = Some(18);
        assert!(tracker.update(&snap, t0 + Duration::from_secs(60)).push.is_empty());

        // 8. Recharges to 25%+ then drains back to 18% -> warns again
        snap.bluetooth.devices[1].battery = Some(26);
        assert!(tracker.update(&snap, t0 + Duration::from_secs(70)).push.is_empty());
        snap.bluetooth.devices[1].battery = Some(18);
        let d = tracker.update(&snap, t0 + Duration::from_secs(80));
        assert_eq!(d.push.len(), 1);
        assert_eq!(d.push[0].accent, StatusAccent::LowBattery);
    }

    #[test]
    fn semantic_bt_colors_are_distinct_across_dark_and_light_themes() {
        let dark = Palette::default();
        let normal = bt_battery_color(&dark, Some(80), false);
        let charging = bt_battery_color(&dark, Some(64), true);
        let low = bt_battery_color(&dark, Some(14), false);
        assert_eq!(normal, dark.accent_action);
        assert!(charging.1 > charging.0 && charging.1 > charging.2);
        assert!(low.0 > low.1 + 0.35);

        let light = reko_lib::appearance::find_builtin("light_green")
            .unwrap()
            .colors
            .to_palette()
            .unwrap();
        let l_charging = bt_battery_color(&light, Some(64), true);
        let l_low = bt_battery_color(&light, Some(14), false);
        assert!(l_charging.1 > l_charging.0);
        assert!(l_low.0 > l_low.1 + 0.35);
    }
}
