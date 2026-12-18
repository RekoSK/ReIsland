//! Hyprland IPC workspace tracking and switching via `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE`.
//! Uses `.socket2.sock` (blocking event stream on a background thread, zero idle polling)
//! and `.socket.sock` for workspace queries and dispatches.

use std::collections::HashMap;
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gtk::glib;
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    pub name: String,
    pub label: String,
    pub refresh_hz: Option<u32>,
}

impl MonitorInfo {
    pub fn detail(&self) -> String {
        match self.refresh_hz {
            Some(hz) => format!("{} · {hz} Hz", self.label),
            None => self.label.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HyprEvent {
    Workspaces(WorkspaceState),
    MonitorAdded(MonitorInfo),
    MonitorRemoved(MonitorInfo),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceState {
    /// Sorted positive workspace IDs with windows, plus the active workspace.
    pub ids: Vec<i32>,
    /// Currently active workspace ID.
    pub active: i32,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            ids: vec![1],
            active: 1,
        }
    }
}

impl WorkspaceState {
    pub fn demo() -> Self {
        Self {
            ids: vec![1, 2, 3, 4],
            active: 2,
        }
    }

    pub fn active_index(&self) -> Option<usize> {
        self.ids.iter().position(|&id| id == self.active)
    }

    /// Next or previous workspace ID in the open list (clamped to bounds, or `active + step` when single).
    pub fn step_target(&self, delta: i32) -> i32 {
        let dir = delta.signum();
        if dir == 0 {
            return self.active;
        }
        if self.ids.len() <= 1 {
            return (self.active + dir).max(1);
        }
        let Some(idx) = self.active_index() else {
            return (self.active + dir).max(1);
        };
        if dir > 0 {
            self.ids
                .get(idx + 1)
                .copied()
                .unwrap_or_else(|| self.active + 1)
        } else if idx > 0 {
            self.ids[idx - 1]
        } else {
            (self.active - 1).max(1)
        }
    }

    /// Normalize a raw list of workspace IDs plus the active workspace ID:
    /// drops special workspaces (`id <= 0`), sorts ascending, deduplicates, and guarantees `active` is present.
    pub fn normalized(raw_ids: Vec<i32>, active: i32) -> Self {
        let active = active.max(1);
        let mut ids: Vec<i32> = raw_ids.into_iter().filter(|&id| id > 0).collect();
        if !ids.contains(&active) {
            ids.push(active);
        }
        ids.sort_unstable();
        ids.dedup();
        Self { ids, active }
    }
}

#[derive(Deserialize)]
struct RawMonitor {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    make: String,
    #[serde(default)]
    model: String,
    #[serde(default, rename = "refreshRate")]
    refresh_rate: f64,
}

fn shorten_vendor(make: &str) -> &str {
    let trimmed = make.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("lg ") || lower == "lg" {
        "LG"
    } else if lower.starts_with("samsung") {
        "Samsung"
    } else if lower.starts_with("dell") {
        "Dell"
    } else if lower.starts_with("asus") {
        "ASUS"
    } else if lower.starts_with("lenovo") {
        "Lenovo"
    } else if lower.starts_with("acer") {
        "Acer"
    } else if lower.starts_with("benq") {
        "BenQ"
    } else if lower.starts_with("msi") || lower.contains("micro-star") {
        "MSI"
    } else if lower.starts_with("gigabyte") {
        "Gigabyte"
    } else if lower.starts_with("philips") {
        "Philips"
    } else if lower.starts_with("aoc") {
        "AOC"
    } else if lower.starts_with("hp ") || lower.starts_with("hewlett") {
        "HP"
    } else if lower.starts_with("sony") {
        "Sony"
    } else if lower.starts_with("apple") {
        "Apple"
    } else {
        trimmed
    }
}

fn format_monitor_info(raw: &RawMonitor) -> MonitorInfo {
    let make = shorten_vendor(&raw.make);
    let model = raw.model.trim();
    let label = if !model.is_empty() {
        if !make.is_empty() && !model.to_ascii_lowercase().contains(&make.to_ascii_lowercase()) {
            format!("{make} {model}")
        } else {
            model.to_owned()
        }
    } else if !raw.description.trim().is_empty() {
        raw.description.trim().to_owned()
    } else {
        raw.name.clone()
    };
    let refresh_hz = (raw.refresh_rate.is_finite() && raw.refresh_rate >= 1.0)
        .then(|| raw.refresh_rate.round() as u32);
    MonitorInfo {
        name: raw.name.clone(),
        label,
        refresh_hz,
    }
}

fn parse_monitors_json(raw: &str) -> HashMap<String, MonitorInfo> {
    let Ok(list) = serde_json::from_str::<Vec<RawMonitor>>(raw) else {
        return HashMap::new();
    };
    list.into_iter()
        .map(|m| {
            let info = format_monitor_info(&m);
            (info.name.clone(), info)
        })
        .collect()
}

fn parse_monitor_event(line: &str) -> Option<(bool, String, Option<String>)> {
    let (event, payload) = line.split_once(">>")?;
    match event {
        "monitoradded" => {
            let name = payload.trim();
            (!name.is_empty()).then(|| (true, name.to_owned(), None))
        }
        "monitorremoved" => {
            let name = payload.trim();
            (!name.is_empty()).then(|| (false, name.to_owned(), None))
        }
        "monitoraddedv2" | "monitorremovedv2" => {
            let mut parts = payload.splitn(3, ',');
            let _id = parts.next()?;
            let name = parts.next()?.trim();
            let desc = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            (!name.is_empty()).then(|| (event == "monitoraddedv2", name.to_owned(), desc))
        }
        _ => None,
    }
}

#[derive(Deserialize)]
struct RawWorkspace {
    // Recent Hyprland versions omit the numeric ID for special workspaces.
    id: Option<i32>,
    windows: u32,
}

#[derive(Default)]
struct WorkspaceSnapshot {
    occupied: Vec<i32>,
    active: i32,
}

impl WorkspaceSnapshot {
    fn from_replies(active: &str, workspaces: &str) -> Option<Self> {
        let active: RawWorkspace = serde_json::from_str(active).ok()?;
        let list: Vec<RawWorkspace> = serde_json::from_str(workspaces).ok()?;
        let occupied = list
            .into_iter()
            .filter(|workspace| workspace.windows > 0)
            .filter_map(|workspace| workspace.id)
            .collect();
        Some(Self {
            occupied,
            active: active.id?,
        })
    }

    fn visible(&self) -> WorkspaceState {
        WorkspaceState::normalized(self.occupied.clone(), self.active)
    }
}

#[derive(Clone)]
struct HyprSockets {
    command: PathBuf,
    events: PathBuf,
}

impl HyprSockets {
    fn discover() -> Option<Self> {
        let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
        let sig = sig.trim();
        if sig.is_empty() {
            return None;
        }
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let base = runtime_dir.join("hypr").join(sig);
        let command = base.join(".socket.sock");
        let events = base.join(".socket2.sock");
        if command.exists() && events.exists() {
            return Some(Self { command, events });
        }
        // Fallback for older Hyprland installs that placed sockets directly under `/tmp/hypr`.
        let legacy = PathBuf::from("/tmp/hypr").join(sig);
        let legacy_cmd = legacy.join(".socket.sock");
        let legacy_ev = legacy.join(".socket2.sock");
        if legacy_cmd.exists() && legacy_ev.exists() {
            return Some(Self {
                command: legacy_cmd,
                events: legacy_ev,
            });
        }
        None
    }

    fn request(&self, payload: &str) -> Option<String> {
        let mut stream = UnixStream::connect(&self.command).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        stream.write_all(payload.as_bytes()).ok()?;
        let mut out = String::new();
        stream.read_to_string(&mut out).ok()?;
        Some(out)
    }

    fn query_workspaces(&self) -> Option<WorkspaceSnapshot> {
        let active = self.request("j/activeworkspace")?;
        let workspaces = self.request("j/workspaces")?;
        WorkspaceSnapshot::from_replies(&active, &workspaces)
    }

    fn query_monitors(&self) -> HashMap<String, MonitorInfo> {
        self.request("j/monitors")
            .map(|raw| parse_monitors_json(&raw))
            .unwrap_or_default()
    }

    fn dispatch_workspace(&self, id: i32) -> bool {
        if id <= 0 {
            return false;
        }
        // Lua-configured Hyprland expects a Lua dispatcher expression. Older releases
        // and Hyprland sessions using a hyprlang config accept the legacy syntax.
        match self.request(&format!(r#"/dispatch hl.dsp.focus({{ workspace = "{id}" }})"#)) {
            Some(reply) if reply.trim() == "ok" => true,
            Some(_) => self
                .request(&format!("/dispatch workspace {id}"))
                .is_some_and(|reply| reply.trim() == "ok"),
            None => false,
        }
    }
}

pub struct HyprlandWatcher {
    sockets: Option<HyprSockets>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HyprlandWatcher {
    /// Connect to Hyprland's IPC event stream and emit [`HyprEvent`] updates on the GLib main loop.
    /// Returns the watcher plus the initial workspace state (or a sensible default if Hyprland isn't detected).
    pub fn start(
        on_event: impl Fn(HyprEvent) + 'static,
    ) -> (Self, WorkspaceState) {
        let sockets = HyprSockets::discover();
        let snapshot = sockets
            .as_ref()
            .and_then(HyprSockets::query_workspaces)
            .unwrap_or_default();
        let initial = snapshot.visible();

        let stop = Arc::new(AtomicBool::new(false));
        let Some(thread_sockets) = sockets.clone() else {
            return (
                Self {
                    sockets: None,
                    stop,
                    handle: None,
                },
                initial,
            );
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HyprEvent>();
        let stop_flag = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("reisland-hypr".into())
            .spawn(move || {
                let initial_monitors = thread_sockets.query_monitors();
                run_event_loop(thread_sockets, snapshot, initial_monitors, tx, stop_flag);
            })
            .ok();

        glib::MainContext::default().spawn_local(async move {
            while let Some(ev) = rx.recv().await {
                let mut latest_ws = None;
                let mut monitor_events = Vec::new();
                match ev {
                    HyprEvent::Workspaces(ws) => latest_ws = Some(ws),
                    other => monitor_events.push(other),
                }
                while let Ok(next_ev) = rx.try_recv() {
                    match next_ev {
                        HyprEvent::Workspaces(ws) => latest_ws = Some(ws),
                        other => monitor_events.push(other),
                    }
                }
                if let Some(state) = latest_ws {
                    on_event(HyprEvent::Workspaces(state));
                }
                for ev in monitor_events {
                    on_event(ev);
                }
            }
        });

        (
            Self {
                sockets,
                stop,
                handle,
            },
            initial,
        )
    }

    pub fn switch_workspace(&self, id: i32) -> bool {
        self.sockets
            .as_ref()
            .is_some_and(|sock| sock.dispatch_workspace(id))
    }
}

impl Drop for HyprlandWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.handle.take();
    }
}

fn is_workspace_event(line: &str) -> bool {
    let Some((event, _)) = line.split_once(">>") else {
        return false;
    };
    matches!(
        event,
        "workspace"
            | "workspacev2"
            | "focusedmon"
            | "focusedmonv2"
            | "createworkspace"
            | "createworkspacev2"
            | "destroyworkspace"
            | "destroyworkspacev2"
            | "moveworkspace"
            | "moveworkspacev2"
            | "renameworkspace"
            | "openwindow"
            | "closewindow"
            | "movewindow"
            | "movewindowv2"
    )
}

/// Fast-path parser for `workspace>>N` / `workspacev2>>N,name` / `focusedmon>>MON,N`
/// as a fallback when a workspace query fails.
fn parse_quick_active_workspace(line: &str) -> Option<i32> {
    let (event, payload) = line.split_once(">>")?;
    match event {
        "workspace" => payload.trim().parse::<i32>().ok().filter(|&id| id > 0),
        "workspacev2" => payload
            .split(',')
            .next()?
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|&id| id > 0),
        "focusedmon" => payload
            .split(',')
            .nth(1)?
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|&id| id > 0),
        "focusedmonv2" => payload
            .split(',')
            .nth(1)?
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|&id| id > 0),
        _ => None,
    }
}

fn run_event_loop(
    sockets: HyprSockets,
    mut snapshot: WorkspaceSnapshot,
    mut known_monitors: HashMap<String, MonitorInfo>,
    tx: tokio::sync::mpsc::UnboundedSender<HyprEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut last = snapshot.visible();
    let mut recent_mon_events: HashMap<(String, bool), Instant> = HashMap::new();
    while !stop.load(Ordering::Relaxed) {
        let Ok(stream) = UnixStream::connect(&sockets.events) else {
            thread::sleep(Duration::from_millis(800));
            continue;
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while !stop.load(Ordering::Relaxed) {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if let Some((added, name, desc)) = parse_monitor_event(trimmed) {
                        let now = Instant::now();
                        let dedup_key = (name.clone(), added);
                        if recent_mon_events
                            .get(&dedup_key)
                            .is_some_and(|ts| now.saturating_duration_since(*ts) < Duration::from_millis(800))
                        {
                            continue;
                        }
                        recent_mon_events.insert(dedup_key, now);
                        let event = if added {
                            let refreshed = sockets.query_monitors();
                            let info = refreshed.get(&name).cloned().unwrap_or_else(|| MonitorInfo {
                                name: name.clone(),
                                label: desc.unwrap_or_else(|| name.clone()),
                                refresh_hz: None,
                            });
                            known_monitors.insert(name, info.clone());
                            HyprEvent::MonitorAdded(info)
                        } else {
                            let info = known_monitors.remove(&name).unwrap_or_else(|| MonitorInfo {
                                name: name.clone(),
                                label: desc.unwrap_or_else(|| name.clone()),
                                refresh_hz: None,
                            });
                            HyprEvent::MonitorRemoved(info)
                        };
                        if tx.send(event).is_err() {
                            return;
                        }
                        continue;
                    }
                    if !is_workspace_event(trimmed) {
                        continue;
                    }
                    if let Some(next) = sockets.query_workspaces() {
                        snapshot = next;
                    } else if let Some(active) = parse_quick_active_workspace(trimmed) {
                        snapshot.active = active;
                    } else {
                        continue;
                    }
                    let next = snapshot.visible();
                    if next != last {
                        last = next.clone();
                        if tx.send(HyprEvent::Workspaces(next)).is_err() {
                            return;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        thread::sleep(Duration::from_millis(400));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_filters_special_workspaces() {
        let ws = WorkspaceState::normalized(vec![-98, 4, 2, 2, 1], 3);
        assert_eq!(ws.ids, vec![1, 2, 3, 4]);
        assert_eq!(ws.active, 3);
        assert_eq!(ws.active_index(), Some(2));
        assert_eq!(ws.step_target(1), 4);
        assert_eq!(ws.step_target(-1), 2);
    }

    #[test]
    fn shows_occupied_workspaces_and_only_the_current_empty_one() {
        let mut snapshot = WorkspaceSnapshot::from_replies(
            r#"{"id":2,"windows":0}"#,
            r#"[
                {"id":5,"windows":1},
                {"id":2,"windows":0},
                {"id":4,"windows":0,"ispersistent":true},
                {"type":"special","windows":1},
                {"id":-99,"windows":1},
                {"id":1,"windows":3}
            ]"#,
        )
        .unwrap();
        assert_eq!(snapshot.visible().ids, vec![1, 2, 5]);

        // An event can change the active workspace before the next successful query.
        snapshot.active = 4;
        assert_eq!(snapshot.visible().ids, vec![1, 4, 5]);
        snapshot.active = 1;
        assert_eq!(snapshot.visible().ids, vec![1, 5]);
    }

    #[test]
    fn parses_hyprland_socket2_workspace_events() {
        assert!(is_workspace_event("workspace>>3"));
        assert!(is_workspace_event("workspacev2>>4,code"));
        assert!(is_workspace_event("createworkspace>>5"));
        assert!(is_workspace_event("destroyworkspacev2>>2,term"));
        assert!(is_workspace_event("openwindow>>abc,2,foot,Terminal"));
        assert!(is_workspace_event("closewindow>>abc"));
        assert!(is_workspace_event("movewindow>>abc,5"));
        assert!(is_workspace_event("movewindowv2>>abc,5,web"));
        assert!(!is_workspace_event("activewindow>>kitty,zsh"));

        assert_eq!(parse_quick_active_workspace("workspace>>5"), Some(5));
        assert_eq!(parse_quick_active_workspace("workspacev2>>2,web"), Some(2));
        assert_eq!(parse_quick_active_workspace("focusedmon>>eDP-1,4"), Some(4));
        assert_eq!(parse_quick_active_workspace("workspace>>-99"), None);
    }

    #[test]
    fn parses_hyprland_monitor_events_and_json() {
        assert_eq!(
            parse_monitor_event("monitoradded>>DP-1"),
            Some((true, String::from("DP-1"), None))
        );
        assert_eq!(
            parse_monitor_event("monitoraddedv2>>1,DP-1,LG Electronics LG ULTRAGEAR"),
            Some((
                true,
                String::from("DP-1"),
                Some(String::from("LG Electronics LG ULTRAGEAR"))
            ))
        );
        assert_eq!(
            parse_monitor_event("monitorremovedv2>>1,DP-1,LG"),
            Some((false, String::from("DP-1"), Some(String::from("LG"))))
        );

        let raw = r#"[
            {"name":"DP-1","make":"LG Electronics","model":"27GL850","description":"LG 27GL850","refreshRate":143.998}
        ]"#;
        let map = parse_monitors_json(raw);
        let mon = map.get("DP-1").unwrap();
        assert_eq!(mon.label, "LG 27GL850");
        assert_eq!(mon.refresh_hz, Some(144));
        assert_eq!(mon.detail(), "LG 27GL850 · 144 Hz");
    }
}
