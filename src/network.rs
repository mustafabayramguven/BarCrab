//! On-demand, zero-polling network & Bluetooth controller via `nmcli` / `bluetoothctl` / `rfkill`.
//!
//! Runs on a single sleeping worker thread (`0.0%` idle CPU) and queries Wi-Fi/Ethernet/Bluetooth
//! state ONLY on startup (once) or when the user opens/interacts with the Network tab.

use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

use calloop::channel::Sender;
use tracing::debug;

use crate::event::{AppEvent, NetworkState, WifiNetwork};

#[derive(Debug)]
enum NetCommand {
    Refresh { rescan: bool },
    SetWifiEnabled(bool),
    ConnectWifi(String),
    DisconnectDevice(String),
    SetBluetoothEnabled(bool),
}

/// Non-blocking handle for querying and controlling Wi-Fi, Ethernet, and Bluetooth.
#[derive(Clone)]
pub struct NetworkController {
    tx: mpsc::Sender<NetCommand>,
}

impl NetworkController {
    pub fn start(event_tx: Sender<AppEvent>) -> Self {
        let (tx, rx) = mpsc::channel::<NetCommand>();
        let _ = thread::Builder::new()
            .name("barcrab-net".into())
            .spawn(move || run_worker(rx, event_tx));
        Self { tx }
    }

    pub fn refresh(&self, rescan: bool) {
        let _ = self.tx.send(NetCommand::Refresh { rescan });
    }

    pub fn set_wifi_enabled(&self, enabled: bool) {
        let _ = self.tx.send(NetCommand::SetWifiEnabled(enabled));
    }

    pub fn connect_wifi(&self, ssid: String) {
        let _ = self.tx.send(NetCommand::ConnectWifi(ssid));
    }

    pub fn disconnect_device(&self, device: String) {
        let _ = self.tx.send(NetCommand::DisconnectDevice(device));
    }

    pub fn set_bluetooth_enabled(&self, enabled: bool) {
        let _ = self.tx.send(NetCommand::SetBluetoothEnabled(enabled));
    }
}

fn run_worker(rx: mpsc::Receiver<NetCommand>, event_tx: Sender<AppEvent>) {
    // One lightweight status check on startup (no active Wi-Fi scan)
    let _ = event_tx.send(AppEvent::NetworkUpdated(query_network_state(false)));

    while let Ok(cmd) = rx.recv() {
        match cmd {
            NetCommand::Refresh { rescan } => {
                let state = query_network_state(rescan);
                let _ = event_tx.send(AppEvent::NetworkUpdated(state));
            }
            NetCommand::SetWifiEnabled(on) => {
                let arg = if on { "on" } else { "off" };
                let _ = Command::new("nmcli")
                    .args(["radio", "wifi", arg])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = event_tx.send(AppEvent::NetworkUpdated(query_network_state(false)));
            }
            NetCommand::ConnectWifi(ssid) => {
                debug!("Connecting to Wi-Fi SSID `{ssid}` via nmcli");
                let _ = Command::new("nmcli")
                    .args(["dev", "wifi", "connect", &ssid])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = event_tx.send(AppEvent::NetworkUpdated(query_network_state(false)));
            }
            NetCommand::DisconnectDevice(dev) => {
                if !dev.is_empty() {
                    let _ = Command::new("nmcli")
                        .args(["dev", "disconnect", &dev])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let _ = event_tx.send(AppEvent::NetworkUpdated(query_network_state(false)));
            }
            NetCommand::SetBluetoothEnabled(on) => {
                let arg = if on { "on" } else { "off" };
                let bt_ok = Command::new("bluetoothctl")
                    .args(["power", arg])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if !bt_ok {
                    let rf_arg = if on { "unblock" } else { "block" };
                    let _ = Command::new("rfkill")
                        .args([rf_arg, "bluetooth"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let _ = event_tx.send(AppEvent::NetworkUpdated(query_network_state(false)));
            }
        }
    }
}

fn query_network_state(rescan: bool) -> NetworkState {
    let mut state = NetworkState {
        bluetooth_enabled: query_bluetooth_enabled(),
        ..NetworkState::default()
    };

    // Check Wi-Fi radio state via nmcli
    let radio_out = Command::new("nmcli")
        .args(["radio", "wifi"])
        .env("LC_ALL", "C")
        .output();

    let Ok(radio) = radio_out else {
        // nmcli absent — fall back to basic ip/sysfs interface check
        state.ip_addr = query_primary_ipv4();
        state.connected = !state.ip_addr.is_empty();
        if state.connected {
            state.active_name = "Connected".into();
        }
        return state;
    };

    state.nmcli_available = true;
    state.wifi_enabled = String::from_utf8_lossy(&radio.stdout)
        .trim()
        .eq_ignore_ascii_case("enabled");

    // Active connection info
    if let Ok(active_out) = Command::new("nmcli")
        .args([
            "-t",
            "-f",
            "NAME,TYPE,DEVICE",
            "connection",
            "show",
            "--active",
        ])
        .env("LC_ALL", "C")
        .output()
    {
        let stdout = String::from_utf8_lossy(&active_out.stdout);
        for line in stdout.lines() {
            let parts = split_nmcli_terse(line);
            if parts.len() < 3 {
                continue;
            }
            let conn_type = parts[1].as_str();
            if conn_type.contains("loopback") || conn_type == "bridge" || conn_type == "tun" {
                continue;
            }
            state.connected = true;
            state.active_name = parts[0].clone();
            state.is_wifi = conn_type.contains("wireless") || conn_type.contains("wifi");
            state.device = parts[2].clone();
            break;
        }
    }

    state.ip_addr = query_primary_ipv4();

    // Wi-Fi list (using cached scan unless user explicitly pressed Rescan)
    if state.wifi_enabled {
        let rescan_arg = if rescan { "yes" } else { "no" };
        if let Ok(wifi_out) = Command::new("nmcli")
            .args([
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY",
                "dev",
                "wifi",
                "list",
                "--rescan",
                rescan_arg,
            ])
            .env("LC_ALL", "C")
            .output()
        {
            let stdout = String::from_utf8_lossy(&wifi_out.stdout);
            state.wifi_networks = parse_nmcli_wifi_list(&stdout);
            if let Some(active) = state.wifi_networks.iter().find(|n| n.in_use) {
                state.signal = active.signal;
                if state.active_name.is_empty() {
                    state.active_name = active.ssid.clone();
                }
            }
        }
    }

    state
}

fn query_primary_ipv4() -> String {
    let Ok(out) = Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .env("LC_ALL", "C")
        .output()
    else {
        return String::new();
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if let Some(idx) = cols.iter().position(|&c| c == "inet") {
            if let Some(cidr) = cols.get(idx + 1) {
                return cidr.split('/').next().unwrap_or("").to_string();
            }
        }
    }
    String::new()
}

fn query_bluetooth_enabled() -> bool {
    if let Ok(out) = Command::new("bluetoothctl")
        .arg("show")
        .env("LC_ALL", "C")
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            for line in s.lines() {
                if let Some(val) = line.trim().strip_prefix("Powered:") {
                    return val.trim().eq_ignore_ascii_case("yes");
                }
            }
        }
    }
    false
}

/// Split an `nmcli -t` line honoring backslash-escaped colons (`\:`).
pub fn split_nmcli_terse(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                cur.push(next);
            }
        } else if ch == ':' {
            fields.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    fields.push(cur);
    fields
}

/// Parse `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY dev wifi list` output into deduplicated networks.
pub fn parse_nmcli_wifi_list(output: &str) -> Vec<WifiNetwork> {
    let mut nets: Vec<WifiNetwork> = Vec::new();

    for line in output.lines() {
        let fields = split_nmcli_terse(line);
        if fields.len() < 4 {
            continue;
        }
        let in_use = fields[0].trim() == "*";
        let ssid = fields[1].trim().to_string();
        if ssid.is_empty() {
            continue;
        }
        let signal = fields[2].trim().parse::<u8>().unwrap_or(0).min(100);
        let secured = !fields[3].trim().is_empty() && fields[3].trim() != "--";

        if let Some(existing) = nets.iter_mut().find(|n| n.ssid == ssid) {
            if in_use {
                existing.in_use = true;
            }
            if signal > existing.signal {
                existing.signal = signal;
            }
        } else {
            nets.push(WifiNetwork {
                ssid,
                signal,
                secured,
                in_use,
            });
        }
    }

    // Active connection first, then strongest signal
    nets.sort_by(|a, b| {
        b.in_use
            .cmp(&a.in_use)
            .then_with(|| b.signal.cmp(&a.signal))
    });
    nets.truncate(12);
    nets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nmcli_wifi_terse_with_escaped_colons() {
        let sample = "\
*:My\\:HomeWifi:84:WPA2
 :Office5G:62:WPA2 WPA3
 :My\\:HomeWifi:45:WPA2
 :CafeOpen:55:--
";
        let parsed = parse_nmcli_wifi_list(sample);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].ssid, "My:HomeWifi");
        assert!(parsed[0].in_use);
        assert_eq!(parsed[0].signal, 84);
        assert!(parsed[0].secured);
        assert_eq!(parsed[1].ssid, "Office5G");
        assert!(!parsed[2].secured);
    }
}
