//! Lightweight on-demand Linux telemetry (`/proc/stat`, `/proc/meminfo`) sampled ONLY
//! while the Expanded Control Hub is open, plus initial `/sys/class/power_supply` battery probe.

use std::fs;
use std::path::Path;

use crate::event::{BatteryState, TelemetrySnapshot};

/// Stateful delta sampler for `/proc/stat` CPU utilization and `/proc/meminfo` RAM usage.
#[derive(Debug, Default)]
pub struct TelemetrySampler {
    prev_total: u64,
    prev_idle: u64,
}

impl TelemetrySampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sample current CPU % and RAM usage directly from `/proc`.
    /// Intended to be invoked ONLY while `NotchMode::ExpandedHub` is active.
    pub fn sample(&mut self) -> TelemetrySnapshot {
        let cpu_percent = self.sample_cpu();
        let (ram_used_gib, ram_total_gib) = sample_meminfo();
        TelemetrySnapshot {
            cpu_percent,
            ram_used_gib,
            ram_total_gib,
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

fn sample_meminfo() -> (f32, f32) {
    let Ok(raw) = fs::read_to_string("/proc/meminfo") else {
        return (0.0, 0.0);
    };
    parse_meminfo(&raw)
}

fn parse_meminfo(raw: &str) -> (f32, f32) {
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
        return (0.0, 0.0);
    }
    let used_kb = total_kb.saturating_sub(avail_kb);
    const KIB_PER_GIB: f32 = 1024.0 * 1024.0;
    (used_kb as f32 / KIB_PER_GIB, total_kb as f32 / KIB_PER_GIB)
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
    fn parses_proc_stat_and_meminfo() {
        let stat = "cpu  100 10 40 800 50 0 0 0 0 0\ncpu0 50 5 20 400 25 0 0 0 0 0\n";
        let (total, idle) = parse_proc_stat_cpu(stat).unwrap();
        assert_eq!(total, 1000);
        assert_eq!(idle, 850);

        let mem = "MemTotal:       16777216 kB\nMemFree:         2097152 kB\nMemAvailable:    8388608 kB\n";
        let (used, total_g) = parse_meminfo(mem);
        assert!((total_g - 16.0).abs() < 0.01);
        assert!((used - 8.0).abs() < 0.01);
    }
}
