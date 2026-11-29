//! Single-threaded asynchronous, debounced, value-coalescing `ddcutil` worker for external
//! DDC/CI monitor brightness control (VCP `0x10`).
//!
//! Guarantees:
//! - Never blocks the Wayland UI thread (all I2C calls run off-thread).
//! - Non-blocking startup discovery so the bar appears instantaneously.
//! - Debounces & coalesces rapid slider drags / held keybinds so ONLY the latest value is sent.
//! - Never spawns overlapping `ddcutil` processes on the same I2C bus.
//! - Degrades gracefully if `ddcutil` is missing or `/dev/i2c-*` permissions are lacking.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use calloop::channel::Sender;
use tracing::{debug, info, warn};

use crate::config::{BrightnessConfig, ManualExternalDisplay};
use crate::event::{AppEvent, ExternalDisplayState};

#[derive(Debug)]
enum DdcCommand {
    SetBrightness {
        bus: u8,
        percent: u8,
    },
    UpdateConfig {
        debounce_ms: u64,
        extra_args: Vec<String>,
    },
    Rediscover(Vec<ManualExternalDisplay>),
}

/// Non-blocking handle communicating with the single dedicated `ddcutil` worker thread.
#[derive(Clone)]
pub struct DdcWorker {
    tx: mpsc::Sender<DdcCommand>,
}

impl DdcWorker {
    /// Spawn the background `ddcutil` worker thread and schedule async startup discovery.
    pub fn start(cfg: &BrightnessConfig, event_tx: Sender<AppEvent>) -> Self {
        let (tx, rx) = mpsc::channel::<DdcCommand>();
        let enabled = cfg.enable_ddcutil;
        let debounce_ms = cfg.ddcutil_debounce_ms;
        let extra_args = cfg.ddcutil_extra_args.clone();
        let manual = cfg.external_displays.clone();

        let _ = thread::Builder::new()
            .name("barcrab-ddcutil".into())
            .spawn(move || {
                run_worker(rx, event_tx, enabled, debounce_ms, extra_args, manual);
            });

        Self { tx }
    }

    /// Queue a debounced & coalesced VCP `0x10` brightness write for `bus`.
    pub fn set_brightness(&self, bus: u8, percent: u8) {
        let _ = self.tx.send(DdcCommand::SetBrightness {
            bus,
            percent: percent.min(100),
        });
    }

    /// Apply hot-reloaded debounce & CLI argument changes.
    pub fn update_config(&self, cfg: &BrightnessConfig) {
        let _ = self.tx.send(DdcCommand::UpdateConfig {
            debounce_ms: cfg.ddcutil_debounce_ms,
            extra_args: cfg.ddcutil_extra_args.clone(),
        });
    }

    #[allow(dead_code)]
    pub fn rediscover(&self, manual: Vec<ManualExternalDisplay>) {
        let _ = self.tx.send(DdcCommand::Rediscover(manual));
    }
}

struct PendingWrite {
    percent: u8,
    deadline: Instant,
}

fn run_worker(
    rx: mpsc::Receiver<DdcCommand>,
    event_tx: Sender<AppEvent>,
    enabled: bool,
    mut debounce_ms: u64,
    mut extra_args: Vec<String>,
    manual: Vec<ManualExternalDisplay>,
) {
    let mut ddc_usable = true;

    if enabled {
        match discover_displays(&manual) {
            Ok(mut displays) => {
                // Read initial VCP 0x10 brightness for each discovered display
                for disp in &mut displays {
                    if let Some(pct) = read_vcp_brightness(disp.bus) {
                        disp.brightness = pct;
                    }
                }
                if !displays.is_empty() {
                    info!(
                        "Discovered {} external DDC/CI display(s): {}",
                        displays.len(),
                        displays
                            .iter()
                            .map(|d| format!("{} (bus {})", d.name, d.bus))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                } else {
                    debug!("No external DDC/CI displays detected");
                }
                let _ = event_tx.send(AppEvent::ExternalDisplaysDiscovered(displays));
            }
            Err(DdcError::NotInstalled) => {
                info!("`ddcutil` not installed; external monitor brightness controls disabled");
                ddc_usable = false;
            }
            Err(DdcError::PermissionDenied(detail)) => {
                warn!(
                    "External monitor brightness unavailable (I2C permission error: {detail}). \
                     Ensure the `i2c-dev` kernel module is loaded and run `sudo usermod -aG i2c $USER`."
                );
                ddc_usable = false;
            }
            Err(DdcError::Other(msg)) => {
                warn!("`ddcutil detect` failed: {msg}");
            }
        }
    }

    let mut pending: HashMap<u8, PendingWrite> = HashMap::new();
    let mut warned_write_error = false;

    loop {
        let msg = if pending.is_empty() {
            // Sleep completely when idle -> 0.0% CPU!
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        } else {
            let now = Instant::now();
            let earliest = pending.values().map(|p| p.deadline).min().unwrap_or(now);
            if earliest <= now {
                None
            } else {
                match rx.recv_timeout(earliest.saturating_duration_since(now)) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        };

        if let Some(cmd) = msg {
            handle_command(
                cmd,
                &mut pending,
                &mut debounce_ms,
                &mut extra_args,
                &event_tx,
                &mut ddc_usable,
            );
            // Drain any immediately queued commands to coalesce bursts right away
            while let Ok(more) = rx.try_recv() {
                handle_command(
                    more,
                    &mut pending,
                    &mut debounce_ms,
                    &mut extra_args,
                    &event_tx,
                    &mut ddc_usable,
                );
            }
        }

        // Flush all buses whose debounce deadline has expired (sequentially, one I2C op at a time)
        let now = Instant::now();
        let ready_buses: Vec<u8> = pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(&bus, _)| bus)
            .collect();

        for bus in ready_buses {
            let Some(item) = pending.remove(&bus) else {
                continue;
            };
            if !ddc_usable {
                continue;
            }
            if let Err(err) = write_vcp_brightness(bus, item.percent, &extra_args) {
                if !warned_write_error {
                    warn!("ddcutil setvcp failed on bus {bus}: {err}");
                    warned_write_error = true;
                } else {
                    debug!("ddcutil setvcp failed on bus {bus}: {err}");
                }
            }
            // Drain any fresh updates that arrived during the slow 150-800ms I2C call
            while let Ok(more) = rx.try_recv() {
                handle_command(
                    more,
                    &mut pending,
                    &mut debounce_ms,
                    &mut extra_args,
                    &event_tx,
                    &mut ddc_usable,
                );
            }
        }
    }
}

fn handle_command(
    cmd: DdcCommand,
    pending: &mut HashMap<u8, PendingWrite>,
    debounce_ms: &mut u64,
    extra_args: &mut Vec<String>,
    event_tx: &Sender<AppEvent>,
    ddc_usable: &mut bool,
) {
    match cmd {
        DdcCommand::SetBrightness { bus, percent } => {
            let deadline = Instant::now() + Duration::from_millis((*debounce_ms).clamp(20, 2000));
            pending.insert(bus, PendingWrite { percent, deadline });
        }
        DdcCommand::UpdateConfig {
            debounce_ms: ms,
            extra_args: args,
        } => {
            *debounce_ms = ms;
            *extra_args = args;
        }
        DdcCommand::Rediscover(manual) => {
            if let Ok(mut displays) = discover_displays(&manual) {
                *ddc_usable = true;
                for d in &mut displays {
                    if let Some(pct) = read_vcp_brightness(d.bus) {
                        d.brightness = pct;
                    }
                }
                let _ = event_tx.send(AppEvent::ExternalDisplaysDiscovered(displays));
            }
        }
    }
}

enum DdcError {
    NotInstalled,
    PermissionDenied(String),
    Other(String),
}

fn discover_displays(
    manual: &[ManualExternalDisplay],
) -> Result<Vec<ExternalDisplayState>, DdcError> {
    if !manual.is_empty() {
        return Ok(manual
            .iter()
            .map(|m| ExternalDisplayState {
                bus: m.bus,
                name: m.name.clone(),
                brightness: 50,
            })
            .collect());
    }

    let output = Command::new("ddcutil")
        .args(["detect", "--brief"])
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                DdcError::NotInstalled
            } else {
                DdcError::Other(e.to_string())
            }
        })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}\n{stderr}");

    if combined.to_ascii_lowercase().contains("permission denied")
        || combined.to_ascii_lowercase().contains("eacces")
        || combined.to_ascii_lowercase().contains("no /dev/i2c")
    {
        return Err(DdcError::PermissionDenied(
            stderr
                .trim()
                .lines()
                .next()
                .unwrap_or("EACCES on /dev/i2c-*")
                .to_string(),
        ));
    }

    let mut parsed = parse_ddcutil_detect(&stdout);
    if parsed.is_empty() {
        // Fallback to `--terse` format on older/different ddcutil builds
        if let Ok(terse) = Command::new("ddcutil")
            .args(["detect", "--terse"])
            .env("LC_ALL", "C")
            .output()
        {
            let t_stdout = String::from_utf8_lossy(&terse.stdout);
            parsed = parse_ddcutil_detect(&t_stdout);
        }
    }
    Ok(parsed)
}

fn read_vcp_brightness(bus: u8) -> Option<u8> {
    let out = Command::new("ddcutil")
        .args(["getvcp", "10", "--bus", &bus.to_string(), "--brief"])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_getvcp_brief(&stdout)
}

fn write_vcp_brightness(bus: u8, percent: u8, extra_args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new("ddcutil");
    cmd.args([
        "setvcp",
        "10",
        &percent.min(100).to_string(),
        "--bus",
        &bus.to_string(),
    ]);
    for arg in extra_args {
        if !arg.trim().is_empty() {
            cmd.arg(arg);
        }
    }
    let out = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("exit status {}", out.status)
        } else {
            err
        })
    }
}

/// Parse both `ddcutil detect --brief` and `ddcutil detect --terse` output cleanly,
/// skipping `Invalid display` entries (such as eDP laptop panels).
pub fn parse_ddcutil_detect(output: &str) -> Vec<ExternalDisplayState> {
    let mut displays = Vec::new();
    let mut in_valid_display = false;
    let mut current_bus: Option<u8> = None;
    let mut current_name: Option<String> = None;

    let flush = |displays: &mut Vec<ExternalDisplayState>,
                 valid: bool,
                 bus: &mut Option<u8>,
                 name: &mut Option<String>| {
        if valid {
            if let Some(b) = bus.take() {
                let label = name
                    .take()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Monitor {b}"));
                if !displays.iter().any(|d| d.bus == b) {
                    displays.push(ExternalDisplayState {
                        bus: b,
                        name: label,
                        brightness: 50,
                    });
                }
            }
        }
        *bus = None;
        *name = None;
    };

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("Display ") {
            flush(
                &mut displays,
                in_valid_display,
                &mut current_bus,
                &mut current_name,
            );
            in_valid_display = true;
            continue;
        }
        if line.starts_with("Invalid display") || line.starts_with("Phantom display") {
            flush(
                &mut displays,
                in_valid_display,
                &mut current_bus,
                &mut current_name,
            );
            in_valid_display = false;
            continue;
        }
        if !in_valid_display {
            continue;
        }

        if let Some(rest) = line.strip_prefix("I2C bus:") {
            if let Some(num_str) = rest.trim().rsplit("/dev/i2c-").next() {
                if let Ok(bus) = num_str.trim().parse::<u8>() {
                    current_bus = Some(bus);
                }
            }
        } else if let Some(rest) = line.strip_prefix("Monitor:") {
            // Format: `DEL:DELL U2723QE:ABC123` -> extract clean model name
            let parts: Vec<&str> = rest.trim().split(':').collect();
            let model = parts
                .get(1)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .or_else(|| parts.first().map(|s| s.trim()).filter(|s| !s.is_empty()));
            if let Some(m) = model {
                current_name = Some(m.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("Model:") {
            let m = rest.trim();
            if !m.is_empty() {
                current_name = Some(m.to_string());
            }
        }
    }

    flush(
        &mut displays,
        in_valid_display,
        &mut current_bus,
        &mut current_name,
    );
    displays
}

/// Parse `ddcutil getvcp 10 --brief` output: `VCP 10 C 65 100` -> `Some(65)`.
pub fn parse_getvcp_brief(output: &str) -> Option<u8> {
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        // Standard brief format: `VCP 10 C <current> <max>`
        if parts.len() >= 5 && parts[0] == "VCP" && parts[1].eq_ignore_ascii_case("10") {
            let cur = parts[3].parse::<u32>().ok()?;
            let max = parts[4].parse::<u32>().ok()?.max(1);
            let pct = ((cur as f32 / max as f32) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8;
            return Some(pct);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ddcutil_brief_and_skips_invalid_displays() {
        let sample = r#"
Invalid display
   I2C bus:  /dev/i2c-1
   Monitor:  LGD:eDP Panel:

Display 1
   I2C bus:  /dev/i2c-4
   DRM connector: card1-DP-1
   Monitor:  DEL:DELL U2723QE:9X2M3P3

Display 2
   I2C bus:  /dev/i2c-6
   Monitor:  GSM:LG ULTRAGEAR:
"#;
        let found = parse_ddcutil_detect(sample);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].bus, 4);
        assert_eq!(found[0].name, "DELL U2723QE");
        assert_eq!(found[1].bus, 6);
        assert_eq!(found[1].name, "LG ULTRAGEAR");
    }

    #[test]
    fn parses_getvcp_brief_normalized() {
        assert_eq!(parse_getvcp_brief("VCP 10 C 65 100\n"), Some(65));
        assert_eq!(parse_getvcp_brief("VCP 10 C 128 255\n"), Some(50));
        assert_eq!(parse_getvcp_brief("VCP 10 ERR\n"), None);
    }
}
