//! Reactive Hyprland compositor backend over `.socket2.sock` (events) and `.socket.sock` (queries/dispatch).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;

use calloop::channel::Sender;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::compositor::CompositorBackend;
use crate::event::{AppEvent, WorkspaceInfo};

pub struct HyprlandBackend {
    cmd_socket: PathBuf,
    event_socket: PathBuf,
}

impl HyprlandBackend {
    pub fn detect() -> Option<Self> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
        if sig.is_empty() {
            return None;
        }

        let mut candidates = Vec::new();
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            if !xdg.is_empty() {
                candidates.push(PathBuf::from(xdg).join("hypr").join(&sig));
            }
        }
        candidates.push(PathBuf::from("/tmp/hypr").join(&sig));

        for base in candidates {
            let cmd_socket = base.join(".socket.sock");
            let event_socket = base.join(".socket2.sock");
            if event_socket.exists() {
                return Some(Self {
                    cmd_socket,
                    event_socket,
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
        let _ = thread::Builder::new()
            .name("barcrab-hyprland".into())
            .spawn(move || run_event_loop(&cmd_socket, &event_socket, tx));
    }

    fn focus_workspace(&self, id: i64) {
        let cmd_socket = self.cmd_socket.clone();
        let _ = thread::Builder::new()
            .name("barcrab-hypr-cmd".into())
            .spawn(move || {
                let _ = hypr_request(&cmd_socket, &format!("dispatch workspace {id}"));
            });
    }
}

#[derive(Debug, Deserialize)]
struct HyprWorkspace {
    id: i64,
    name: String,
    #[serde(default)]
    monitor: String,
    #[serde(default)]
    windows: i64,
}

#[derive(Debug, Deserialize)]
struct HyprMonitor {
    name: String,
    #[serde(default)]
    focused: bool,
    #[serde(rename = "activeWorkspace")]
    active_workspace: Option<HyprWorkspaceRef>,
}

#[derive(Debug, Deserialize)]
struct HyprWorkspaceRef {
    id: i64,
}

#[derive(Debug, Deserialize)]
struct HyprActiveWindow {
    #[serde(default)]
    title: String,
    #[serde(default)]
    class: String,
}

fn hypr_request(cmd_socket: &Path, command: &str) -> Option<String> {
    let mut stream = UnixStream::connect(cmd_socket).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut out = String::new();
    stream.read_to_string(&mut out).ok()?;
    Some(out)
}

fn refresh_workspaces(cmd_socket: &Path, tx: &Sender<AppEvent>) {
    let active_ws_id = hypr_request(cmd_socket, "j/activeworkspace")
        .and_then(|s| serde_json::from_str::<HyprWorkspace>(&s).ok())
        .map(|w| w.id);

    let focused_mon = hypr_request(cmd_socket, "j/monitors")
        .and_then(|s| serde_json::from_str::<Vec<HyprMonitor>>(&s).ok())
        .and_then(|mons| mons.into_iter().find(|m| m.focused));

    if let Some(ref mon) = focused_mon {
        let _ = tx.send(AppEvent::FocusedOutputChanged(mon.name.clone()));
    }

    let active_id = active_ws_id.or_else(|| {
        focused_mon
            .as_ref()
            .and_then(|m| m.active_workspace.as_ref().map(|w| w.id))
    });

    if let Some(raw) = hypr_request(cmd_socket, "j/workspaces") {
        if let Ok(mut list) = serde_json::from_str::<Vec<HyprWorkspace>>(&raw) {
            list.retain(|w| w.id > 0);
            list.sort_by_key(|w| w.id);
            let mapped = list
                .into_iter()
                .map(|w| WorkspaceInfo {
                    id: w.id,
                    label: w.name,
                    output: if w.monitor.is_empty() {
                        None
                    } else {
                        Some(w.monitor)
                    },
                    active: Some(w.id) == active_id,
                    occupied: w.windows > 0,
                    urgent: false,
                })
                .collect();
            let _ = tx.send(AppEvent::WorkspacesUpdated(mapped));
        }
    }
}

fn refresh_active_window(cmd_socket: &Path, tx: &Sender<AppEvent>) {
    if let Some(raw) = hypr_request(cmd_socket, "j/activewindow") {
        if let Ok(win) = serde_json::from_str::<HyprActiveWindow>(&raw) {
            let label = if !win.title.is_empty() {
                win.title
            } else {
                win.class
            };
            let _ = tx.send(AppEvent::ActiveWindowChanged(label));
        }
    }
}

fn parse_hypr_event_line(line: &str) -> Option<(&str, &str)> {
    line.trim_end_matches(&['\r', '\n'][..]).split_once(">>")
}

fn run_event_loop(cmd_socket: &Path, event_socket: &Path, tx: Sender<AppEvent>) {
    refresh_workspaces(cmd_socket, &tx);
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
                    "workspace" | "workspacev2" | "createworkspace" | "createworkspacev2"
                    | "destroyworkspace" | "destroyworkspacev2" | "moveworkspace"
                    | "moveworkspacev2" => {
                        refresh_workspaces(cmd_socket, &tx);
                    }
                    "focusedmon" | "focusedmonv2" => {
                        if let Some((mon, _)) = data.split_once(',') {
                            let _ = tx.send(AppEvent::FocusedOutputChanged(mon.to_string()));
                        }
                        refresh_workspaces(cmd_socket, &tx);
                    }
                    "activewindow" => {
                        let title = match data.split_once(',') {
                            Some((_class, title)) if !title.is_empty() => title.to_string(),
                            Some((class, _)) => class.to_string(),
                            None => data.to_string(),
                        };
                        let _ = tx.send(AppEvent::ActiveWindowChanged(title));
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
            parse_hypr_event_line("focusedmon>>DP-1,3\n"),
            Some(("focusedmon", "DP-1,3"))
        );
    }
}
