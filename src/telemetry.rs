//! Lightweight on-demand Linux telemetry (`/proc/stat`, `/proc/meminfo`, `/proc/net/dev`)
//! sampled ONLY while the Expanded Control Hub is open, plus initial `/sys/class/power_supply` probe.

use std::fs;
use std::path::Path;
use std::time::Instant;

use crate::event::{BatteryState, TelemetrySnapshot};

/// Stateful delta sampler for CPU %, RAM usage, and live network RX/TX throughput.
#[derive(Debug, Default)]
pub struct TelemetrySampler {
    prev_total: u64,
    prev_idle: u64,
    prev_net_rx: u64,
    prev_net_tx: u64,
    prev_net_at: Option<Instant>,
}

impl TelemetrySampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset delta baselines when closing the Expanded Hub so the next open starts cleanly.
    pub fn reset(&mut self) {
        self.prev_net_at = None;
    }

    /// Sample current CPU %, RAM usage, and network throughput directly from `/proc`.
    /// Intended to be invoked ONLY while `NotchMode::ExpandedHub` is active.
    pub fn sample(&mut self) -> TelemetrySnapshot {
        let cpu_percent = self.sample_cpu();
        let (ram_used_gib, ram_total_gib, ram_percent) = sample_meminfo();
        let (net_rx_bps, net_tx_bps) = self.sample_net_rates();
        TelemetrySnapshot {
            cpu_percent,
            ram_used_gib,
            ram_total_gib,
            ram_percent,
            net_rx_bps,
            net_tx_bps,
        }
    }

    fn sample_cpu(&mut self) -> f32 {
        let Ok(raw) = fs::read_to_string("/proc/stat") else {
            return 0.0;
        };
        let Some((total, idle)) = parse_proc_stat_cpu(&raw) else {
            return 0.0;
        };
        let prev_total = self.prev_total;
        let prev_idle = self.prev_idle;
        self.prev_total = total;
        self.prev_idle = idle;

        if prev_total == 0 || total <= prev_total {
            return 0.0;
        }
        let d_total = (total - prev_total) as f64;
        let d_idle = idle.saturating_sub(prev_idle) as f64;
        let busy = (d_total - d_idle).max(0.0);
        ((busy / d_total) * 100.0).clamp(0.0, 100.0) as f32
    }

    fn sample_net_rates(&mut self) -> (f64, f64) {
        let Ok(raw) = fs::read_to_string("/proc/net/dev") else {
            return (0.0, 0.0);
        };
        let (rx, tx) = parse_proc_net_dev(&raw);
        let now = Instant::now();
        let Some(prev_at) = self.prev_net_at else {
            self.prev_net_rx = rx;
            self.prev_net_tx = tx;
            self.prev_net_at = Some(now);
            return (0.0, 0.0);
        };

        let elapsed = now.duration_since(prev_at).as_secs_f64();
        let d_rx = rx.saturating_sub(self.prev_net_rx) as f64;
        let d_tx = tx.saturating_sub(self.prev_net_tx) as f64;
        self.prev_net_rx = rx;
        self.prev_net_tx = tx;
        self.prev_net_at = Some(now);

        if elapsed < 0.05 {
            return (0.0, 0.0);
        }
        (d_rx / elapsed, d_tx / elapsed)
    }
}

fn parse_proc_stat_cpu(raw: &str) -> Option<(u64, u64)> {
    let first_line = raw.lines().next()?;
    let mut parts = first_line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0); // idle + iowait
    let total: u64 = vals.iter().sum();
    Some((total, idle))
}

fn sample_meminfo() -> (f32, f32, f32) {
    let Ok(raw) = fs::read_to_string("/proc/meminfo") else {
        return (0.0, 0.0, 0.0);
    };
    parse_meminfo(&raw)
}

fn parse_meminfo(raw: &str) -> (f32, f32, f32) {
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
        if total_kb > 0 && avail_kb > 0 {
            break;
        }
    }
    if total_kb == 0 {
        return (0.0, 0.0, 0.0);
    }
    let used_kb = total_kb.saturating_sub(avail_kb);
    const KIB_PER_GIB: f32 = 1024.0 * 1024.0;
    let pct = ((used_kb as f32 / total_kb as f32) * 100.0).clamp(0.0, 100.0);
    (
        used_kb as f32 / KIB_PER_GIB,
        total_kb as f32 / KIB_PER_GIB,
        pct,
    )
}

/// Sum received and transmitted bytes across all non-loopback interfaces from `/proc/net/dev`.
pub fn parse_proc_net_dev(raw: &str) -> (u64, u64) {
    let mut total_rx = 0u64;
    let mut total_tx = 0u64;

    for line in raw.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface.trim();
        if iface == "lo" || iface.starts_with("docker") || iface.starts_with("veth") {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() >= 9 {
            let rx = cols[0].parse::<u64>().unwrap_or(0);
            let tx = cols[8].parse::<u64>().unwrap_or(0);
            total_rx = total_rx.saturating_add(rx);
            total_tx = total_tx.saturating_add(tx);
        }
    }
    (total_rx, total_tx)
}

/// Compact human-readable network speed formatter (`0 B/s`, `42 K/s`, `3.4 M/s`).
pub fn format_net_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec < 1024.0 {
        format!("{:.0}B", bytes_per_sec.max(0.0))
    } else if bytes_per_sec < 1024.0 * 1024.0 {
        let kb = bytes_per_sec / 1024.0;
        if kb >= 100.0 {
            format!("{kb:.0}K")
        } else {
            format!("{kb:.1}K")
        }
    } else if bytes_per_sec < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1}M", bytes_per_sec / (1024.0 * 1024.0))
    } else {
        format!("{:.1}G", bytes_per_sec / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Probe initial battery state from `/sys/class/power_supply/BAT*` (no polling).
pub fn read_initial_battery() -> BatteryState {
    let base = Path::new("/sys/class/power_supply");
    let Ok(entries) = fs::read_dir(base) else {
        return BatteryState::default();
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
        if kind.trim() != "Battery" {
            continue;
        }
        let cap = fs::read_to_string(p.join("capacity"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        let status = fs::read_to_string(p.join("status")).unwrap_or_default();
        if let Some(percent) = cap {
            let charging = matches!(status.trim(), "Charging" | "Full");
            return BatteryState {
                present: true,
                percent: percent.min(100),
                charging,
            };
        }
    }
    BatteryState::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_meminfo_and_net_dev() {
        let stat = "cpu  100 10 40 800 50 0 0 0 0 0\ncpu0 50 5 20 400 25 0 0 0 0 0\n";
        let (total, idle) = parse_proc_stat_cpu(stat).unwrap();
        assert_eq!(total, 1000);
        assert_eq!(idle, 850);

        let mem = "MemTotal:       16777216 kB\nMemFree:         2097152 kB\nMemAvailable:    8388608 kB\n";
        let (used, total_g, pct) = parse_meminfo(mem);
        assert!((total_g - 16.0).abs() < 0.01);
        assert!((used - 8.0).abs() < 0.01);
        assert!((pct - 50.0).abs() < 0.1);

        let net = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9999999   100    0    0    0     0          0         0  9999999   100    0    0    0     0       0          0
 wlan0: 1048576   900    0    0    0     0          0         0   524288   400    0    0    0     0       0          0
";
        assert_eq!(parse_proc_net_dev(net), (1_048_576, 524_288));
        assert_eq!(format_net_speed(500.0), "500B");
        assert_eq!(format_net_speed(15_360.0), "15.0K");
        assert_eq!(format_net_speed(2_621_440.0), "2.5M");
    }
}
