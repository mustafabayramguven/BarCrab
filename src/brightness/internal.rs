//! Internal laptop display backlight discovery, reactive `inotify` watching (zero polling),
//! and rootless brightness adjustment (`login1.Session.SetBrightness` -> `brightnessctl` fallback).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use calloop::channel::Sender;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, info, warn};

use crate::config::BrightnessConfig;
use crate::event::AppEvent;

/// Discovered internal backlight sysfs device and its reactive `inotify` watcher handle.
pub struct InternalBacklight {
    pub device: String,
    pub max_brightness: u32,
    _watcher: Option<RecommendedWatcher>,
}

impl InternalBacklight {
    /// Auto-detect `/sys/class/backlight/*` (honoring `cfg.internal_device`) and start watching
    /// `<device>/brightness` via Linux `inotify`.
    pub fn discover_and_watch(cfg: &BrightnessConfig, tx: Sender<AppEvent>) -> Option<Self> {
        if !cfg.enable_internal {
            return None;
        }

        let dev_path = find_backlight_device(&cfg.internal_device)?;
        let device = dev_path.file_name()?.to_string_lossy().to_string();
        let max_brightness = read_u32(&dev_path.join("max_brightness")).filter(|&m| m > 0)?;
        let initial_raw = read_u32(&dev_path.join("brightness")).unwrap_or(max_brightness);
        let initial_pct = raw_to_percent(initial_raw, max_brightness);

        info!("Detected internal backlight `{device}` ({initial_pct}%, max={max_brightness})");
        let _ = tx.send(AppEvent::InternalBrightnessChanged {
            device: device.clone(),
            percent: initial_pct,
            raw: initial_raw,
            max: max_brightness,
            show_osd: false,
        });

        let watcher =
            watch_sysfs_brightness(&dev_path, device.clone(), max_brightness, initial_raw, tx);

        Some(Self {
            device,
            max_brightness,
            _watcher: watcher,
        })
    }

    pub fn percent_to_raw(&self, percent: u8) -> u32 {
        let clamped = percent.min(100) as f32 / 100.0;
        let raw = (clamped * self.max_brightness as f32).round() as u32;
        // Avoid accidentally turning laptop panel completely black when dragging near 1%
        if percent > 0 && raw == 0 {
            1
        } else {
            raw.min(self.max_brightness)
        }
    }
}

pub fn raw_to_percent(raw: u32, max: u32) -> u8 {
    if max == 0 {
        return 0;
    }
    ((raw as f32 / max as f32) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn find_backlight_device(override_name: &str) -> Option<PathBuf> {
    let base = Path::new("/sys/class/backlight");
    if !base.exists() {
        return None;
    }

    let trimmed = override_name.trim();
    if !trimmed.is_empty() {
        let p = base.join(trimmed);
        if p.join("brightness").exists() {
            return Some(p);
        }
        warn!(
            "Configured internal backlight `{trimmed}` not found in /sys/class/backlight; auto-detecting"
        );
    }

    let mut candidates: Vec<(u8, u32, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(base) else {
        return None;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.join("brightness").exists() {
            continue;
        }
        let max = read_u32(&path.join("max_brightness")).unwrap_or(0);
        if max == 0 {
            continue;
        }
        // Prefer firmware > platform > raw (standard Linux backlight hierarchy)
        let btype = fs::read_to_string(path.join("type")).unwrap_or_default();
        let rank = match btype.trim() {
            "firmware" => 3,
            "platform" => 2,
            "raw" => 1,
            _ => 0,
        };
        candidates.push((rank, max, path));
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.into_iter().next().map(|(_, _, p)| p)
}

fn watch_sysfs_brightness(
    dev_path: &Path,
    device: String,
    max_brightness: u32,
    initial_raw: u32,
    tx: Sender<AppEvent>,
) -> Option<RecommendedWatcher> {
    let brightness_file = dev_path.join("brightness");
    let actual_file = dev_path.join("actual_brightness");
    let watch_target = if brightness_file.exists() {
        brightness_file.clone()
    } else {
        return None;
    };

    let last_raw = Arc::new(AtomicU32::new(initial_raw));
    let last_raw_cb = Arc::clone(&last_raw);
    let read_path = brightness_file;
    let alt_path = actual_file;

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else {
            return;
        };
        if !matches!(ev.kind, EventKind::Modify(_) | EventKind::Any) {
            return;
        }
        let Some(raw) = read_u32(&read_path).or_else(|| read_u32(&alt_path)) else {
            return;
        };
        let prev = last_raw_cb.swap(raw, Ordering::Relaxed);
        if raw != prev {
            let pct = raw_to_percent(raw, max_brightness);
            let _ = tx.send(AppEvent::InternalBrightnessChanged {
                device: device.clone(),
                percent: pct,
                raw,
                max: max_brightness,
                show_osd: true,
            });
        }
    })
    .ok()?;

    if let Err(err) = watcher.watch(&watch_target, RecursiveMode::NonRecursive) {
        debug!("Could not watch {}: {err}", watch_target.display());
        return None;
    }

    debug!("Watching {} via inotify", watch_target.display());
    Some(watcher)
}
