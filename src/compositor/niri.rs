//! Reactive Niri compositor backend over `$NIRI_SOCKET` (`Request::EventStream`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;

use calloop::channel::Sender;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::compositor::CompositorBackend;
use crate::event::{AppEvent, WorkspaceInfo};

pub struct NiriBackend {
    socket_path: PathBuf,
}

impl NiriBackend {
    pub fn detect() -> Option<Self> {
        let sock = std::env::var_os("NIRI_SOCKET")?;
        if sock.is_empty() {
            return None;
        }
        let path = PathBuf::from(sock);
        if path.exists() && UnixStream::connect(&path).is_ok() {
            Some(Self { socket_path: path })
        } else {
            None
        }
    }
}

impl CompositorBackend for NiriBackend {
    fn name(&self) -> &'static str {
        "niri"
    }

    fn start(&self, tx: Sender<AppEvent>) {
        let path = self.socket_path.clone();
        let _ = thread::Builder::new()
            .name("barcrab-niri".into())
            .spawn(move || run_event_stream(path, tx));
    }

    fn focus_workspace(&self, id: i64) {
        let path = self.socket_path.clone();
        let _ = thread::Builder::new()
            .name("barcrab-niri-cmd".into())
            .spawn(move || {
                let Ok(mut stream) = UnixStream::connect(&path) else {
                    return;
                };
                let cmd = format!(
                    "{{\"Action\":{{\"FocusWorkspace\":{{\"reference\":{{\"Id\":{id}}}}}}}}}\n"
                );
                let _ = stream.write_all(cmd.as_bytes());
                let _ = stream.flush();
            });
    }
}

#[derive(Debug, Clone, Deserialize)]
struct NiriWorkspace {
    id: u64,
    idx: u8,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_urgent: bool,
    #[serde(default)]
    active_window_id: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct NiriWindow {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    workspace_id: Option<u64>,
    #[serde(default)]
    is_focused: bool,
}

#[derive(Default)]
struct NiriTracker {
    workspaces: Vec<NiriWorkspace>,
    windows: HashMap<u64, NiriWindow>,
    focused_window_id: Option<u64>,
    focused_output: String,
}

impl NiriTracker {
    fn apply_event(&mut self, line: &str, tx: &Sender<AppEvent>) {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let Some(obj) = val.as_object() else {
            return;
        };

        if let Some(ev) = obj.get("WorkspacesChanged") {
            if let Some(ws_val) = ev.get("workspaces") {
                if let Ok(ws_list) = serde_json::from_value::<Vec<NiriWorkspace>>(ws_val.clone()) {
                    self.workspaces = ws_list;
                    self.emit_workspaces(tx);
                    self.emit_focused_output(tx);
                }
            }
        } else if let Some(ev) = obj.get("WorkspaceActivated") {
            let id = ev.get("id").and_then(|v| v.as_u64());
            let focused = ev.get("focused").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(target_id) = id {
                let target_output = self
                    .workspaces
                    .iter()
                    .find(|w| w.id == target_id)
                    .and_then(|w| w.output.clone());
                for w in &mut self.workspaces {
                    if w.output == target_output {
                        w.is_active = w.id == target_id;
                    }
                    if focused {
                        w.is_focused = w.id == target_id;
                    }
                }
                self.emit_workspaces(tx);
                self.emit_focused_output(tx);
            }
        } else if let Some(ev) = obj.get("WorkspaceUrgencyChanged") {
            if let (Some(id), Some(urgent)) = (
                ev.get("id").and_then(|v| v.as_u64()),
                ev.get("urgent").and_then(|v| v.as_bool()),
            ) {
                if let Some(w) = self.workspaces.iter_mut().find(|w| w.id == id) {
                    w.is_urgent = urgent;
                    self.emit_workspaces(tx);
                }
            }
        } else if let Some(ev) = obj.get("WindowsChanged") {
            if let Some(win_val) = ev.get("windows") {
                if let Ok(list) = serde_json::from_value::<Vec<NiriWindow>>(win_val.clone()) {
                    self.windows.clear();
                    self.focused_window_id = None;
                    for w in list {
                        if w.is_focused {
                            self.focused_window_id = Some(w.id);
                        }
                        self.windows.insert(w.id, w);
                    }
                    self.emit_workspaces(tx);
                    self.emit_active_window(tx);
                }
            }
        } else if let Some(ev) = obj.get("WindowOpenedOrChanged") {
            if let Some(win_val) = ev.get("window") {
                if let Ok(w) = serde_json::from_value::<NiriWindow>(win_val.clone()) {
                    let focused = w.is_focused;
                    let wid = w.id;
                    if focused {
                        for existing in self.windows.values_mut() {
                            existing.is_focused = false;
                        }
                        self.focused_window_id = Some(wid);
                    }
                    self.windows.insert(wid, w);
                    self.emit_workspaces(tx);
                    self.emit_active_window(tx);
                }
            }
        } else if let Some(ev) = obj.get("WindowClosed") {
            if let Some(id) = ev.get("id").and_then(|v| v.as_u64()) {
                self.windows.remove(&id);
                if self.focused_window_id == Some(id) {
                    self.focused_window_id = None;
                }
                self.emit_workspaces(tx);
                self.emit_active_window(tx);
            }
        } else if let Some(ev) = obj.get("WindowFocusChanged") {
            let id = ev.get("id").and_then(|v| v.as_u64());
            self.focused_window_id = id;
            for (wid, w) in &mut self.windows {
                w.is_focused = Some(*wid) == id;
            }
            self.emit_active_window(tx);
        }
    }

    fn emit_workspaces(&self, tx: &Sender<AppEvent>) {
        // Show workspaces for the currently focused output (or all if single/unknown output)
        let active_output = self
            .workspaces
            .iter()
            .find(|w| w.is_focused)
            .or_else(|| self.workspaces.iter().find(|w| w.is_active))
            .and_then(|w| w.output.as_deref());

        let mut list: Vec<&NiriWorkspace> = self
            .workspaces
            .iter()
            .filter(|w| active_output.is_none() || w.output.as_deref() == active_output)
            .collect();
        list.sort_by_key(|w| w.idx);

        let mapped: Vec<WorkspaceInfo> = list
            .into_iter()
            .map(|w| {
                let occupied = w.active_window_id.is_some()
                    || self
                        .windows
                        .values()
                        .any(|win| win.workspace_id == Some(w.id));
                let label = w
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| w.idx.to_string());
                WorkspaceInfo {
                    id: w.id as i64,
                    label,
                    output: w.output.clone(),
                    active: w.is_focused || w.is_active,
                    occupied,
                    urgent: w.is_urgent,
                }
            })
            .collect();

        let _ = tx.send(AppEvent::WorkspacesUpdated(mapped));
    }

    fn emit_focused_output(&mut self, tx: &Sender<AppEvent>) {
        if let Some(out) = self
            .workspaces
            .iter()
            .find(|w| w.is_focused)
            .and_then(|w| w.output.as_deref())
        {
            if self.focused_output != out {
                self.focused_output = out.to_string();
                let _ = tx.send(AppEvent::FocusedOutputChanged(self.focused_output.clone()));
            }
        }
    }

    fn emit_active_window(&self, tx: &Sender<AppEvent>) {
        let title = self
            .focused_window_id
            .and_then(|id| self.windows.get(&id))
            .map(|w| {
                w.title
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .or(w.app_id.as_deref())
                    .unwrap_or("")
                    .to_string()
            })
            .unwrap_or_default();
        let _ = tx.send(AppEvent::ActiveWindowChanged(title));
    }
}

fn run_event_stream(path: PathBuf, tx: Sender<AppEvent>) {
    let mut stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(err) => {
            warn!("Failed to connect to Niri IPC {}: {err}", path.display());
            return;
        }
    };

    if let Err(err) = stream.write_all(b"\"EventStream\"\n") {
        warn!("Failed to request Niri EventStream: {err}");
        return;
    }
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut tracker = NiriTracker::default();

    // First line is the reply `{"Ok":"Handled"}`
    if reader.read_line(&mut line).is_ok() {
        debug!("Niri EventStream handshake: {}", line.trim());
    }

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                debug!("Niri IPC stream closed");
                break;
            }
            Ok(_) => {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    tracker.apply_event(trimmed, &tx);
                }
            }
            Err(err) => {
                warn!("Niri IPC read error: {err}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_niri_workspaces_and_focus_events() {
        let (tx, rx) = calloop::channel::channel();
        let mut tracker = NiriTracker::default();

        tracker.apply_event(
            r#"{"WorkspacesChanged":{"workspaces":[{"id":10,"idx":1,"name":null,"output":"eDP-1","is_active":true,"is_focused":true,"active_window_id":42},{"id":11,"idx":2,"name":"code","output":"eDP-1","is_active":false,"is_focused":false,"active_window_id":null}]}}"#,
            &tx,
        );
        tracker.apply_event(
            r#"{"WindowsChanged":{"windows":[{"id":42,"title":"BarCrab — Helix","app_id":"foot","workspace_id":10,"is_focused":true}]}}"#,
            &tx,
        );

        let mut saw_ws = false;
        let mut saw_output = false;
        let mut saw_title = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AppEvent::WorkspacesUpdated(ws) => {
                    assert_eq!(ws.len(), 2);
                    assert_eq!(ws[0].label, "1");
                    assert!(ws[0].active);
                    assert!(ws[0].occupied);
                    assert_eq!(ws[1].label, "code");
                    saw_ws = true;
                }
                AppEvent::FocusedOutputChanged(out) => {
                    assert_eq!(out, "eDP-1");
                    saw_output = true;
                }
                AppEvent::ActiveWindowChanged(t) => {
                    assert_eq!(t, "BarCrab — Helix");
                    saw_title = true;
                }
                _ => {}
            }
        }
        assert!(saw_ws && saw_output && saw_title);
    }
}
