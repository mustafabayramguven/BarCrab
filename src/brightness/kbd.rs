//! Keyboard backlight discovery & reactive sysfs fallback watching (`/sys/class/leds/*kbd_backlight*`),
//! complementing `org.freedesktop.UPower.KbdBacklight` over D-Bus.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use calloop::channel::Sender;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, info, warn};

use crate::config::BrightnessConfig;
use crate::event::AppEvent;

/// Sysfs keyboard backlight device handle (used directly or as fallback when UPower is absent).
pub struct SysfsKbdBacklight {
    pub device: String,
    _watcher: Option<RecommendedWatcher>,
}

impl SysfsKbdBacklight {
    pub fn discover_and_watch(cfg: &BrightnessConfig, tx: Sender<AppEvent>) -> Option<Self> {
        if !cfg.enable_kbd_backlight {
            return None;
        }

        let dev_path = find_kbd_led_device(&cfg.kbd_device)?;
        let device = dev_path.file_name()?.to_string_lossy().to_string();
        let max_brightness = read_u32(&dev_path.join("max_brightness")).filter(|&m| m > 0)?;
        let initial = read_u32(&dev_path.join("brightness")).unwrap_or(0);

        info!("Detected sysfs keyboard backlight `{device}` ({initial}/{max_brightness})");
        let _ = tx.send(AppEvent::KbdBacklightChanged {
            level: initial.min(max_brightness),
            max: max_brightness,
            show_osd: false,
        });

        let watcher = watch_kbd_sysfs(&dev_path, max_brightness, initial, tx);
        Some(Self {
            device,
            _watcher: watcher,
        })
    }
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn find_kbd_led_device(override_name: &str) -> Option<PathBuf> {
    let base = Path::new("/sys/class/leds");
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
            "Configured keyboard backlight `{trimmed}` not found in /sys/class/leds; auto-detecting"
        );
    }

    let Ok(entries) = fs::read_dir(base) else {
        return None;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.contains("kbd_backlight") || name.contains("kbd-backlight") {
            let p = entry.path();
            if p.join("brightness").exists() && read_u32(&p.join("max_brightness")).unwrap_or(0) > 0
            {
                return Some(p);
            }
        }
    }
    None
}

fn watch_kbd_sysfs(
    dev_path: &Path,
    max_brightness: u32,
    initial: u32,
    tx: Sender<AppEvent>,
) -> Option<RecommendedWatcher> {
    let file = dev_path.join("brightness");
    if !file.exists() {
        return None;
    }
    let last_val = Arc::new(AtomicU32::new(initial));
    let last_cb = Arc::clone(&last_val);
    let read_path = file.clone();

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else {
            return;
        };
        if !matches!(ev.kind, EventKind::Modify(_) | EventKind::Any) {
            return;
        }
        let Some(val) = read_u32(&read_path) else {
            return;
        };
        let clamped = val.min(max_brightness);
        let prev = last_cb.swap(clamped, Ordering::Relaxed);
        if clamped != prev {
            let _ = tx.send(AppEvent::KbdBacklightChanged {
                level: clamped,
                max: max_brightness,
                show_osd: true,
            });
        }
    })
    .ok()?;

    if let Err(err) = watcher.watch(&file, RecursiveMode::NonRecursive) {
        debug!("Could not watch {}: {err}", file.display());
        return None;
    }
    debug!("Watching {} via inotify", file.display());
    Some(watcher)
}

/// Compute the next keyboard backlight level cleanly for both discrete (`max <= 10`)
/// and high-resolution (`max > 10`) hardware controllers.
pub fn step_kbd_level(current: u32, max: u32, delta: i32) -> u32 {
    if max == 0 {
        return 0;
    }
    if max <= 10 {
        (current as i32 + delta).clamp(0, max as i32) as u32
    } else {
        // For 0..=255 keyboard backlights, scale +/-1 into crisp ~10% steps unless caller passes larger delta
        let effective = if delta.abs() <= 2 {
            delta * ((max as f32 * 0.125).round() as i32).max(1)
        } else {
            delta
        };
        (current as i32 + effective).clamp(0, max as i32) as u32
    }
}

/// Cycle keyboard backlight level: `0 -> 1 -> ... -> max -> 0` (or 4 crisp stops when `max > 10`).
pub fn cycle_kbd_level(current: u32, max: u32) -> u32 {
    if max == 0 {
        return 0;
    }
    if max <= 10 {
        if current >= max {
            0
        } else {
            current + 1
        }
    } else {
        let stops = [0, max / 3, (max * 2) / 3, max];
        stops.into_iter().find(|&s| s > current).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discrete_and_continuous_kbd_stepping() {
        assert_eq!(step_kbd_level(1, 3, 1), 2);
        assert_eq!(step_kbd_level(3, 3, 1), 3);
        assert_eq!(step_kbd_level(0, 3, -1), 0);
        assert_eq!(cycle_kbd_level(0, 3), 1);
        assert_eq!(cycle_kbd_level(3, 3), 0);

        assert_eq!(cycle_kbd_level(0, 255), 85);
        assert_eq!(cycle_kbd_level(85, 255), 170);
        assert_eq!(cycle_kbd_level(170, 255), 255);
        assert_eq!(cycle_kbd_level(255, 255), 0);
    }
}
