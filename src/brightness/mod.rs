//! Unified brightness & lighting coordinator (internal panel, external DDC/CI monitors,
//! and keyboard backlight) with compositor-aware `auto` target routing.

pub mod ddc;
pub mod internal;
pub mod kbd;

use calloop::channel::Sender;

use crate::brightness::ddc::DdcWorker;
use crate::brightness::internal::InternalBacklight;
use crate::brightness::kbd::SysfsKbdBacklight;
use crate::config::BrightnessConfig;
use crate::dbus::DbusHandle;
use crate::event::AppEvent;

/// Holds the active hardware watchers and background `ddcutil` worker.
pub struct BrightnessManager {
    pub internal: Option<InternalBacklight>,
    pub ddc: DdcWorker,
    pub kbd_sysfs: Option<SysfsKbdBacklight>,
}

impl BrightnessManager {
    pub fn start(cfg: &BrightnessConfig, tx: Sender<AppEvent>) -> Self {
        let internal = InternalBacklight::discover_and_watch(cfg, tx.clone());
        let ddc = DdcWorker::start(cfg, tx.clone());
        let kbd_sysfs = SysfsKbdBacklight::discover_and_watch(cfg, tx);
        Self {
            internal,
            ddc,
            kbd_sysfs,
        }
    }

    pub fn update_config(&self, cfg: &BrightnessConfig) {
        self.ddc.update_config(cfg);
    }

    /// Set internal laptop panel brightness non-blockingly (`login1` -> `brightnessctl` fallback).
    pub fn set_internal_percent(&self, percent: u8, dbus: &DbusHandle) {
        if let Some(ref internal) = self.internal {
            let raw = internal.percent_to_raw(percent);
            dbus.set_login1_brightness("backlight", internal.device.clone(), raw);
        }
    }

    /// Queue a debounced & coalesced `ddcutil` VCP `0x10` write on the dedicated worker thread.
    pub fn set_external_percent(&self, bus: u8, percent: u8) {
        self.ddc.set_brightness(bus, percent);
    }

    /// Set keyboard backlight level preferring `UPower.KbdBacklight` over D-Bus, with automatic
    /// fallback to `login1("leds", ...)` -> `brightnessctl`.
    pub fn set_kbd_level(&self, level: u32, dbus: &DbusHandle) {
        let fallback_dev = self.kbd_sysfs.as_ref().map(|k| k.device.clone());
        dbus.set_kbd_backlight(level, fallback_dev);
    }
}

/// Determine whether a focused Wayland output name corresponds to an internal laptop panel.
pub fn is_internal_output_name(output: &str) -> bool {
    let lower = output.trim().to_ascii_lowercase();
    lower.starts_with("edp")
        || lower.starts_with("lvds")
        || lower.starts_with("dsi")
        || lower.contains("embedded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_internal_vs_external_output_names() {
        assert!(is_internal_output_name("eDP-1"));
        assert!(is_internal_output_name("LVDS-1"));
        assert!(!is_internal_output_name("DP-1"));
        assert!(!is_internal_output_name("HDMI-A-1"));
    }
}
