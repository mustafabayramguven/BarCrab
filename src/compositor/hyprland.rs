//! Reactive Hyprland compositor backend over `.socket2.sock` (events) and `.socket.sock` (queries/dispatch).
//!
//! Hardened for modern Hyprland (0.40+ / 0.5x):
//! - Auto-discovers `$XDG_RUNTIME_DIR/hypr/<HIS>` even when launched via systemd without `$HYPRLAND_INSTANCE_SIGNATURE`.
//! - Uses official `[flags]/command` framing (`j/workspaces`, `/dispatch workspace <id>`) with immediate write-half shutdown
//!   and short timeouts so Hyprland's synchronous socket1 never stalls.
//! - Null-safe JSON parsing (`monitor` / `name` / `activeWorkspace` may be `null` on special/headless workspaces).
//! - Falls back to `hyprctl -j` if direct socket1 query fails, and updates live from `.socket2.sock` events.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use calloop::channel::Sender;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::compositor::CompositorBackend;
use crate::event::{AppEvent, WorkspaceInfo};

pub struct HyprlandBackend {
    cmd_socket: PathBuf,
    event_socket: PathBuf,
    min_workspaces: i64,
    track_cursor: bool,
    target_output: Arc<Mutex<String>>,
}

impl HyprlandBackend {
    pub fn detect(min_workspaces: u8, track_cursor: bool) -> Option<Self> {
        let mut bases: Vec<PathBuf> = Vec::new();

        // 1. Primary: explicit $HYPRLAND_INSTANCE_SIGNATURE
        if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
            if !sig.is_empty() {
                if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
                    if !xdg.is_empty() {
                        bases.push(PathBuf::from(xdg).join("hypr").join(&sig));
                    }
                }
                bases.push(PathBuf::from("/tmp/hypr").join(&sig));
            }
        }

        // 2. Fallback auto-discovery (essential when started via systemd user unit or launcher
        //    that didn't inherit $HYPRLAND_INSTANCE_SIGNATURE!)
        let mut discovered: Vec<(SystemTime, PathBuf)> = Vec::new();
        let mut scan_roots = Vec::new();
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            if !xdg.is_empty() {
                scan_roots.push(PathBuf::from(xdg).join("hypr"));
            }
        }
        scan_roots.push(PathBuf::from("/tmp/hypr"));

        for root in scan_roots {
            if let Ok(entries) = fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() && path.join(".socket2.sock").exists() {
                        let mtime = entry
                            .metadata()
                            .and_then(|m| m.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        discovered.push((mtime, path));
                    }
                }
            }
        }
        // Newest live Hyprland instance first
        discovered.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, p) in discovered {
            if !bases.contains(&p) {
                bases.push(p);
            }
        }

        for base in bases {
            let cmd_socket = base.join(".socket.sock");
            let event_socket = base.join(".socket2.sock");
            if event_socket.exists() && UnixStream::connect(&event_socket).is_ok() {
                return Some(Self {
                    cmd_socket,
                    event_socket,
                    min_workspaces: min_workspaces as i64,
                    track_cursor,
                    target_output: Arc::new(Mutex::new(String::new())),
                });
            }
        }
        None
    }
}

impl CompositorBackend for HyprlandBackend {
    fn name(&self) -> &'static str {
        "hyprland"
    }

    fn start(&self, tx: Sender<AppEvent>) {
        let cmd_socket = self.cmd_socket.clone();
        let event_socket = self.event_socket.clone();
        let min_ws = self.min_workspaces;
        let ev_tx = tx.clone();
        let _ = thread::Builder::new()
            .name("barcrab-hyprland".into())
            .spawn(move || run_event_loop(&cmd_socket, &event_socket, min_ws, ev_tx));

        if self.track_cursor {
            let cur_sock = self.cmd_socket.clone();
            let target_out = Arc::clone(&self.target_output);
            let _ = thread::Builder::new()
                .name("barcrab-hypr-cursor".into())
                .spawn(move || run_cursor_tracker(&cur_sock, target_out, tx));
        }
    }

    fn focus_workspace(&self, id: i64) {
        let cmd_socket = self.cmd_socket.clone();
        let _ = thread::Builder::new()
            .name("barcrab-hypr-cmd".into())
            .spawn(move || {
                // Official Hyprland socket1 format: `[flags]/command args` -> `/dispatch workspace <id>`
                let cmd = format!("/dispatch workspace {id}");
                if hypr_request(&cmd_socket, &cmd).is_none() {
                    let _ = Command::new("hyprctl")
                        .args(["dispatch", "workspace", &id.to_string()])
                        .output();
                }
            });
    }

    fn set_target_output(&self, output: &str) {
        if let Ok(mut guard) = self.target_output.lock() {
            guard.clear();
            guard.push_str(output.trim());
        }
    }
}

/// Send a single synchronous request to Hyprland `.socket.sock`, cleanly shutting down the write half
/// and enforcing a short timeout so Hyprland never blocks.
fn hypr_request(cmd_socket: &Path, command: &str) -> Option<String> {
    let mut stream = UnixStream::connect(cmd_socket).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(700)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    stream.write_all(command.as_bytes()).ok()?;
    stream.flush().ok()?;
    let _ = stream.shutdown(Shutdown::Write);
    let mut out = String::new();
    stream.read_to_string(&mut out).ok()?;
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Query JSON from Hyprland via `.socket.sock`, falling back to `hyprctl -j <cmd>` if needed.
fn hypr_json(cmd_socket: &Path, command: &str) -> Option<Value> {
    let sock_cmd = format!("j/{command}");
    if let Some(raw) = hypr_request(cmd_socket, &sock_cmd) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            return Some(val);
        }
        debug!("Hyprland socket1 returned non-JSON for `{sock_cmd}`: {raw}");
    }

    // Fallback to `hyprctl -j <command>` in case socket framing differs on a custom Hyprland build
    let out = Command::new("hyprctl")
        .args(["-j", command])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Value>(&stdout).ok()
}

#[derive(Default)]
struct HyprState {
    workspaces: BTreeMap<i64, WorkspaceInfo>,
    active_id: Option<i64>,
    focused_monitor: String,
    min_workspaces: i64,
}

impl HyprState {
    fn new(min_workspaces: i64) -> Self {
        Self {
            min_workspaces,
            ..Self::default()
        }
    }

    /// Refresh full workspace & monitor state from Hyprland using null-safe JSON parsing.
    fn refresh_from_hyprland(&mut self, cmd_socket: &Path, tx: &Sender<AppEvent>) {
        // 1. Focused monitor + its active workspace
        if let Some(mons) = hypr_json(cmd_socket, "monitors").and_then(|v| v.as_array().cloned()) {
            if let Some(focused) = mons
                .iter()
                .find(|m| m.get("focused").and_then(Value::as_bool) == Some(true))
                .or_else(|| mons.first())
            {
                if let Some(name) = focused.get("name").and_then(Value::as_str) {
                    if self.focused_monitor != name {
                        self.focused_monitor = name.to_string();
                        let _ =
                            tx.send(AppEvent::FocusedOutputChanged(self.focused_monitor.clone()));
                    }
                }
                if let Some(ws_id) = focused
                    .get("activeWorkspace")
                    .and_then(|w| w.get("id"))
                    .and_then(Value::as_i64)
                {
                    if ws_id > 0 {
                        self.active_id = Some(ws_id);
                    }
                }
            }
        }

        // 2. Active workspace fallback (explicit `j/activeworkspace`)
        if let Some(aw) = hypr_json(cmd_socket, "activeworkspace") {
            if let Some(id) = aw.get("id").and_then(Value::as_i64) {
                if id > 0 {
                    self.active_id = Some(id);
                }
            }
        }

        // 3. All workspaces (`j/workspaces`), null-safe on `monitor`, `name`, `windows`
        if let Some(raw_list) = hypr_json(cmd_socket, "workspaces") {
            if let Some(parsed) = parse_hypr_workspaces_json(&raw_list, self.active_id) {
                self.workspaces.clear();
                for ws in parsed {
                    self.workspaces.insert(ws.id, ws);
                }
                self.emit(tx);
                return;
            }
            warn!("Failed to parse Hyprland `j/workspaces` payload");
        } else {
            debug!("Could not query Hyprland `j/workspaces` via socket1 or hyprctl");
        }

        // Even if `j/workspaces` failed transiently, emit whatever active workspace we know
        if let Some(id) = self.active_id {
            self.ensure_active(id, None);
            self.emit(tx);
        }
    }

    fn ensure_active(&mut self, id: i64, name: Option<&str>) {
        if id <= 0 {
            return;
        }
        self.active_id = Some(id);
        for ws in self.workspaces.values_mut() {
            ws.active = ws.id == id;
            if ws.active {
                ws.urgent = false;
            }
        }
        self.workspaces.entry(id).or_insert_with(|| WorkspaceInfo {
            id,
            label: name
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| id.to_string()),
            output: if self.focused_monitor.is_empty() {
                None
            } else {
                Some(self.focused_monitor.clone())
            },
            active: true,
            occupied: false,
            urgent: false,
        });
    }

    fn emit(&self, tx: &Sender<AppEvent>) {
        let mut combined = self.workspaces.clone();

        // Populate clickable empty numbered slots 1..=min_workspaces for clean Hyprland UX
        if self.min_workspaces > 0 {
            for id in 1..=self.min_workspaces {
                combined.entry(id).or_insert_with(|| WorkspaceInfo {
                    id,
                    label: id.to_string(),
                    output: None,
                    active: self.active_id == Some(id),
                    occupied: false,
                    urgent: false,
                });
            }
        }

        let list: Vec<WorkspaceInfo> = combined.into_values().collect();
        let _ = tx.send(AppEvent::WorkspacesUpdated(list));
    }
}

/// Null-safe parser for Hyprland `j/workspaces` JSON array.
pub fn parse_hypr_workspaces_json(
    val: &Value,
    active_id: Option<i64>,
) -> Option<Vec<WorkspaceInfo>> {
    let arr = val.as_array()?;
    let mut out = Vec::with_capacity(arr.len());

    for item in arr {
        let Some(id) = item.get("id").and_then(Value::as_i64) else {
            continue;
        };
        // Skip negative special/scratchpad workspaces (e.g., -99 `special:magic`)
        if id <= 0 {
            continue;
        }
        let label = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| id.to_string());
        let output = item
            .get("monitor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let windows = item.get("windows").and_then(Value::as_i64).unwrap_or(0);

        out.push(WorkspaceInfo {
            id,
            label,
            output,
            active: active_id == Some(id),
            occupied: windows > 0,
            urgent: false,
        });
    }

    out.sort_by_key(|w| w.id);
    Some(out)
}

fn refresh_active_window(cmd_socket: &Path, tx: &Sender<AppEvent>) {
    if let Some(val) = hypr_json(cmd_socket, "activewindow") {
        let title = val
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| val.get("class").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let _ = tx.send(AppEvent::ActiveWindowChanged(title));
    }
}

fn parse_hypr_event_line(line: &str) -> Option<(&str, &str)> {
    line.trim_end_matches(&['\r', '\n'][..]).split_once(">>")
}

fn run_event_loop(
    cmd_socket: &Path,
    event_socket: &Path,
    min_workspaces: i64,
    tx: Sender<AppEvent>,
) {
    let mut state = HyprState::new(min_workspaces);
    info!(
        "Connecting to Hyprland IPC (cmd={}, events={})",
        cmd_socket.display(),
        event_socket.display()
    );

    state.refresh_from_hyprland(cmd_socket, &tx);
    refresh_active_window(cmd_socket, &tx);

    let stream = match UnixStream::connect(event_socket) {
        Ok(s) => s,
        Err(err) => {
            warn!(
                "Failed to connect to Hyprland event socket {}: {err}",
                event_socket.display()
            );
            return;
        }
    };

    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                debug!("Hyprland event stream closed");
                break;
            }
            Ok(_) => {
                let Some((event, data)) = parse_hypr_event_line(&line) else {
                    continue;
                };
                match event {
                    "workspacev2" => {
                        if let Some((id_str, name)) = data.split_once(',') {
                            if let Ok(id) = id_str.trim().parse::<i64>() {
                                state.ensure_active(id, Some(name.trim()));
                                state.emit(&tx);
                            }
                        }
                        state.refresh_from_hyprland(cmd_socket, &tx);
                    }
                    "workspace" => {
                        if let Ok(id) = data.trim().parse::<i64>() {
                            state.ensure_active(id, Some(data.trim()));
                            state.emit(&tx);
                        }
                        state.refresh_from_hyprland(cmd_socket, &tx);
                    }
                    "createworkspace" | "createworkspacev2" | "destroyworkspace"
                    | "destroyworkspacev2" | "moveworkspace" | "moveworkspacev2"
                    | "renameworkspace" | "openwindow" | "closewindow" | "movewindow"
                    | "movewindowv2" | "configreloaded" => {
                        state.refresh_from_hyprland(cmd_socket, &tx);
                    }
                    "focusedmon" | "focusedmonv2" => {
                        if let Some((mon, ws_part)) = data.split_once(',') {
                            let _ = tx.send(AppEvent::FocusedOutputChanged(mon.to_string()));
                            if let Ok(id) = ws_part.trim().parse::<i64>() {
                                state.ensure_active(id, None);
                                state.emit(&tx);
                            }
                        }
                        state.refresh_from_hyprland(cmd_socket, &tx);
                    }
                    "activewindow" => {
                        let title = match data.split_once(',') {
                            Some((_class, title)) if !title.is_empty() => title.to_string(),
                            Some((class, _)) => class.to_string(),
                            None => data.to_string(),
                        };
                        let _ = tx.send(AppEvent::ActiveWindowChanged(title));
                    }
                    "windowtitle" | "windowtitlev2" => {
                        refresh_active_window(cmd_socket, &tx);
                    }
                    _ => {}
                }
            }
            Err(err) => {
                warn!("Hyprland event stream read error: {err}");
                break;
            }
        }
    }
}

/// Lightweight adaptive global cursor tracker using Hyprland's local `.socket.sock` (`j/cursorpos`).
///
/// Emits `AppEvent::CursorMoved` ONLY when the pointer actually moves by `>= 6px`, and backs off
/// cleanly when stationary so idle redraw stays at `0` frames/sec.
fn run_cursor_tracker(cmd_socket: &Path, target_output: Arc<Mutex<String>>, tx: Sender<AppEvent>) {
    let mut mon_rect = (0.0_f32, 0.0_f32, 1920.0_f32, 1080.0_f32);
    let mut last_mon_refresh = Instant::now() - Duration::from_secs(10);
    let mut last_target = String::new();
    let mut last_pos: Option<(f32, f32)> = None;
    let mut idle_ticks = 0u32;

    loop {
        let desired = target_output.lock().map(|g| g.clone()).unwrap_or_default();
        if desired != last_target || last_mon_refresh.elapsed() >= Duration::from_secs(4) {
            if let Some(rect) = query_monitor_rect(cmd_socket, &desired) {
                mon_rect = rect;
            }
            last_target = desired;
            last_mon_refresh = Instant::now();
        }

        if let Some((cx, cy)) = query_cursor_pos(cmd_socket) {
            let moved = match last_pos {
                Some((px, py)) => (cx - px).abs() >= 6.0 || (cy - py).abs() >= 6.0,
                None => true,
            };
            if moved {
                last_pos = Some((cx, cy));
                idle_ticks = 0;
                let (mx, my, mw, mh) = mon_rect;
                let notch_x = mx + mw * 0.5;
                let norm_x = ((cx - notch_x) / (mw * 0.45).max(1.0)).clamp(-1.0, 1.0);
                let norm_y = ((cy - my) / (mh * 0.72).max(1.0)).clamp(0.0, 1.0);
                let ev = AppEvent::CursorMoved {
                    norm_x,
                    norm_y,
                    local_x: cx - mx,
                    local_y: cy - my,
                };
                if tx.send(ev).is_err() {
                    return;
                }
            } else {
                idle_ticks = idle_ticks.saturating_add(1);
            }
        } else {
            idle_ticks = idle_ticks.saturating_add(1);
        }

        let sleep_ms = if idle_ticks < 8 {
            55
        } else if idle_ticks < 24 {
            120
        } else {
            240
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
}

fn query_cursor_pos(cmd_socket: &Path) -> Option<(f32, f32)> {
    let raw = hypr_request(cmd_socket, "j/cursorpos")?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let x = val.get("x").and_then(Value::as_f64)? as f32;
    let y = val.get("y").and_then(Value::as_f64)? as f32;
    Some((x, y))
}

fn query_monitor_rect(cmd_socket: &Path, target: &str) -> Option<(f32, f32, f32, f32)> {
    let mons = hypr_json(cmd_socket, "monitors")?.as_array()?.clone();
    let chosen = if !target.is_empty() {
        mons.iter()
            .find(|m| m.get("name").and_then(Value::as_str) == Some(target))
    } else {
        None
    }
    .or_else(|| {
        mons.iter()
            .find(|m| m.get("focused").and_then(Value::as_bool) == Some(true))
    })
    .or_else(|| mons.first())?;

    let x = chosen.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let y = chosen.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let scale = chosen
        .get("scale")
        .and_then(Value::as_f64)
        .unwrap_or(1.0)
        .max(0.25) as f32;
    let w = (chosen
        .get("width")
        .and_then(Value::as_f64)
        .unwrap_or(1920.0) as f32)
        / scale;
    let h = (chosen
        .get("height")
        .and_then(Value::as_f64)
        .unwrap_or(1080.0) as f32)
        / scale;
    Some((x, y, w.max(320.0), h.max(200.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprland_socket2_lines() {
        assert_eq!(
            parse_hypr_event_line("activewindow>>kitty,nvim src/main.rs\n"),
            Some(("activewindow", "kitty,nvim src/main.rs"))
        );
        assert_eq!(
            parse_hypr_event_line("workspacev2>>3,code\n"),
            Some(("workspacev2", "3,code"))
        );
    }

    #[test]
    fn parses_hypr_workspaces_with_null_fields_and_special_workspaces() {
        let json: Value = serde_json::from_str(
            r#"[
                {"id": -99, "name": "special:magic", "monitor": null, "windows": 1},
                {"id": 2, "name": "2", "monitor": "DP-1", "windows": 3},
                {"id": 1, "name": "1", "monitor": null, "windows": 0}
            ]"#,
        )
        .unwrap();

        let list = parse_hypr_workspaces_json(&json, Some(2)).expect("null-safe parse");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, 1);
        assert_eq!(list[0].output, None);
        assert!(!list[0].occupied);
        assert!(!list[0].active);
        assert_eq!(list[1].id, 2);
        assert_eq!(list[1].output.as_deref(), Some("DP-1"));
        assert!(list[1].occupied);
        assert!(list[1].active);
    }
}
