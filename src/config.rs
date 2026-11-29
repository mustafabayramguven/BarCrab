//! Configuration schema, auto-generation of `~/.config/barcrab/config.toml`,
//! color parsing, and live hot-reload via Linux inotify.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use calloop::channel::Sender;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tiny_skia::Color;
use tracing::{debug, info, warn};

use crate::event::AppEvent;

pub const APP_NAME: &str = "barcrab";

/// Well-commented default configuration generated on first launch.
pub const DEFAULT_CONFIG_TEMPLATE: &str = r##"# BarCrab — Ultra-Lightweight Animated Wayland Dynamic Notch
# Edit and save this file at any time for live hot-reload with spring transitions.

[appearance]
# Deep obsidian translucent surface (#RRGGBBAA or #RRGGBB)
background = "#0C0E14EC"
# Slightly lifted bottom gradient tint for subtle depth
background_bottom = "#131620EA"
# Crisp 1px inner rim highlight
border = "#FFFFFF20"
# Subtle card/pill fill inside the expanded hub
surface_elevated = "#FFFFFF0F"
# Primary accent color (active workspace, sliders, equalizer)
accent = "#7AA2F7FF"
# Secondary accent color (media / highlights)
accent_secondary = "#9ECE6AFF"
# Typography colors
text_primary = "#F2F4F8FF"
text_secondary = "#9AA4B8FF"
# Font family (supports Nerd Fonts & emoji fallback via cosmic-text)
font_family = "sans-serif"
font_size = 13.0
# Organic bottom corner radius & concave top Bézier wing fillet size (logical px)
corner_radius = 18.0
wing_radius = 14.0

[geometry]
# Compact idle notch dimensions
compact_width = 236
compact_height = 32
# Expanded Control Hub dimensions (height expands slightly if extra external monitors exist)
expanded_width = 430
expanded_height = 228
# Interactive Notification morph dimensions
notification_width = 368
notification_height = 96
# Transient OSD pill dimensions (volume / brightness / keyboard backlight)
osd_width = 276
osd_height = 46
# Layer-shell exclusive zone (0 = float cleanly over windows without reflowing tiles)
exclusive_zone = 0
# Wayland layer: "top" or "overlay"
layer = "top"
# Optional target monitor connector name (e.g. "DP-1", "eDP-1"); empty = compositor default
output = ""
# Open Expanded Hub on hover after a short dwell delay (click always toggles immediately)
hover_opens_hub = true
hover_open_delay_ms = 240
# Grace delay before collapsing hub after pointer leaves
hub_close_delay_ms = 340

[animation]
# Presets: "snappy", "smooth", "bouncy"
preset = "snappy"
# Optional manual overrides (uncomment to fine-tune spring feel)
# stiffness = 420.0
# damping = 34.0

[notifications]
enabled = true
default_timeout_ms = 4500
max_body_lines = 2
dnd_on_startup = false
urgency_low = "#6C7A96FF"
urgency_normal = "#7AA2F7FF"
urgency_critical = "#F7768EFF"

[brightness]
enable_internal = true
# Optional override, e.g. "intel_backlight" or "amdgpu_bl1"
internal_device = ""
# External monitor brightness via ddcutil (fully async & debounced)
enable_ddcutil = true
ddcutil_debounce_ms = 150
ddcutil_step = 5
ddcutil_extra_args = ["--noverify", "--sleep-multiplier", "0.1"]
# Default target for `barcrab ctl brightness auto` if focused output is unknown: "internal" or "external"
auto_default = "internal"
# Keyboard backlight (UPower D-Bus + /sys/class/leds/*kbd_backlight* fallback)
enable_kbd_backlight = true
# Optional override, e.g. "tpacpi::kbd_backlight"
kbd_device = ""

# Optional manual DDC/CI external display mapping (skips or supplements auto-detect):
# [[brightness.external_displays]]
# bus = 4
# name = "Dell U2723QE"

[modules]
workspaces = true
clock = true
clock_format = "%H:%M"
date_format = "%a, %b %d"
media = true
media_equalizer_animate = true
audio = true
audio_step = 5
battery = true
low_battery_threshold = 20
telemetry = true
osd_timeout_ms = 1800
"##;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub appearance: AppearanceConfig,
    pub geometry: GeometryConfig,
    pub animation: AnimationConfig,
    pub notifications: NotificationsConfig,
    pub brightness: BrightnessConfig,
    pub modules: ModulesConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub background: String,
    pub background_bottom: String,
    pub border: String,
    pub surface_elevated: String,
    pub accent: String,
    pub accent_secondary: String,
    pub text_primary: String,
    pub text_secondary: String,
    pub font_family: String,
    pub font_size: f32,
    pub corner_radius: f32,
    pub wing_radius: f32,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            background: "#0C0E14EC".into(),
            background_bottom: "#131620EA".into(),
            border: "#FFFFFF20".into(),
            surface_elevated: "#FFFFFF0F".into(),
            accent: "#7AA2F7FF".into(),
            accent_secondary: "#9ECE6AFF".into(),
            text_primary: "#F2F4F8FF".into(),
            text_secondary: "#9AA4B8FF".into(),
            font_family: "sans-serif".into(),
            font_size: 13.0,
            corner_radius: 18.0,
            wing_radius: 14.0,
        }
    }
}

/// Pre-parsed RGBA colors for fast per-frame rendering without string allocations.
#[derive(Debug, Clone, Copy)]
pub struct ThemeColors {
    pub background: Color,
    pub background_bottom: Color,
    pub border: Color,
    pub surface_elevated: Color,
    pub accent: Color,
    pub accent_secondary: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub urgency_low: Color,
    pub urgency_normal: Color,
    pub urgency_critical: Color,
}

impl ThemeColors {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            background: parse_hex_color(&cfg.appearance.background)
                .unwrap_or_else(|| Color::from_rgba8(12, 14, 20, 236)),
            background_bottom: parse_hex_color(&cfg.appearance.background_bottom)
                .unwrap_or_else(|| Color::from_rgba8(19, 22, 32, 234)),
            border: parse_hex_color(&cfg.appearance.border)
                .unwrap_or_else(|| Color::from_rgba8(255, 255, 255, 32)),
            surface_elevated: parse_hex_color(&cfg.appearance.surface_elevated)
                .unwrap_or_else(|| Color::from_rgba8(255, 255, 255, 15)),
            accent: parse_hex_color(&cfg.appearance.accent)
                .unwrap_or_else(|| Color::from_rgba8(122, 162, 247, 255)),
            accent_secondary: parse_hex_color(&cfg.appearance.accent_secondary)
                .unwrap_or_else(|| Color::from_rgba8(158, 206, 106, 255)),
            text_primary: parse_hex_color(&cfg.appearance.text_primary)
                .unwrap_or_else(|| Color::from_rgba8(242, 244, 248, 255)),
            text_secondary: parse_hex_color(&cfg.appearance.text_secondary)
                .unwrap_or_else(|| Color::from_rgba8(154, 164, 184, 255)),
            urgency_low: parse_hex_color(&cfg.notifications.urgency_low)
                .unwrap_or_else(|| Color::from_rgba8(108, 122, 150, 255)),
            urgency_normal: parse_hex_color(&cfg.notifications.urgency_normal)
                .unwrap_or_else(|| Color::from_rgba8(122, 162, 247, 255)),
            urgency_critical: parse_hex_color(&cfg.notifications.urgency_critical)
                .unwrap_or_else(|| Color::from_rgba8(247, 118, 142, 255)),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct GeometryConfig {
    pub compact_width: u32,
    pub compact_height: u32,
    pub expanded_width: u32,
    pub expanded_height: u32,
    pub notification_width: u32,
    pub notification_height: u32,
    pub osd_width: u32,
    pub osd_height: u32,
    pub exclusive_zone: i32,
    pub layer: String,
    pub output: String,
    pub hover_opens_hub: bool,
    pub hover_open_delay_ms: u64,
    pub hub_close_delay_ms: u64,
}

impl Default for GeometryConfig {
    fn default() -> Self {
        Self {
            compact_width: 236,
            compact_height: 32,
            expanded_width: 430,
            expanded_height: 228,
            notification_width: 368,
            notification_height: 96,
            osd_width: 276,
            osd_height: 46,
            exclusive_zone: 0,
            layer: "top".into(),
            output: String::new(),
            hover_opens_hub: true,
            hover_open_delay_ms: 240,
            hub_close_delay_ms: 340,
        }
    }
}

impl GeometryConfig {
    /// Compute the fixed transparent Wayland layer canvas dimensions large enough
    /// to accommodate every notch state, wings, overshoot, and soft outer shadow.
    pub fn canvas_size(&self, wing_radius: f32) -> (u32, u32) {
        let max_w = self
            .compact_width
            .max(self.expanded_width)
            .max(self.notification_width)
            .max(self.osd_width);
        let max_h = self
            .compact_height
            .max(self.expanded_height + 100) // room for dynamic external monitor rows
            .max(self.notification_height)
            .max(self.osd_height);

        let wing_pad = (wing_radius.ceil() as u32) * 2;
        let width = (max_w + wing_pad + 64).clamp(480, 960);
        let height = (max_h + 36).clamp(240, 460);
        (width, height)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AnimationPreset {
    #[default]
    Snappy,
    Smooth,
    Bouncy,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct AnimationConfig {
    pub preset: AnimationPreset,
    pub stiffness: Option<f32>,
    pub damping: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct NotificationsConfig {
    pub enabled: bool,
    pub default_timeout_ms: u64,
    pub max_body_lines: usize,
    pub dnd_on_startup: bool,
    pub urgency_low: String,
    pub urgency_normal: String,
    pub urgency_critical: String,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_timeout_ms: 4500,
            max_body_lines: 2,
            dnd_on_startup: false,
            urgency_low: "#6C7A96FF".into(),
            urgency_normal: "#7AA2F7FF".into(),
            urgency_critical: "#F7768EFF".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManualExternalDisplay {
    pub bus: u8,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct BrightnessConfig {
    pub enable_internal: bool,
    pub internal_device: String,
    pub enable_ddcutil: bool,
    pub ddcutil_debounce_ms: u64,
    pub ddcutil_step: i32,
    pub ddcutil_extra_args: Vec<String>,
    pub auto_default: String,
    pub enable_kbd_backlight: bool,
    pub kbd_device: String,
    pub external_displays: Vec<ManualExternalDisplay>,
}

impl Default for BrightnessConfig {
    fn default() -> Self {
        Self {
            enable_internal: true,
            internal_device: String::new(),
            enable_ddcutil: true,
            ddcutil_debounce_ms: 150,
            ddcutil_step: 5,
            ddcutil_extra_args: vec![
                "--noverify".into(),
                "--sleep-multiplier".into(),
                "0.1".into(),
            ],
            auto_default: "internal".into(),
            enable_kbd_backlight: true,
            kbd_device: String::new(),
            external_displays: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ModulesConfig {
    pub workspaces: bool,
    pub clock: bool,
    pub clock_format: String,
    pub date_format: String,
    pub media: bool,
    pub media_equalizer_animate: bool,
    pub audio: bool,
    pub audio_step: i32,
    pub battery: bool,
    pub low_battery_threshold: u8,
    pub telemetry: bool,
    pub osd_timeout_ms: u64,
}

impl Default for ModulesConfig {
    fn default() -> Self {
        Self {
            workspaces: true,
            clock: true,
            clock_format: "%H:%M".into(),
            date_format: "%a, %b %d".into(),
            media: true,
            media_equalizer_animate: true,
            audio: true,
            audio_step: 5,
            battery: true,
            low_battery_threshold: 20,
            telemetry: true,
            osd_timeout_ms: 1800,
        }
    }
}

/// Resolve `~/.config/barcrab/config.toml` respecting `$XDG_CONFIG_HOME`.
pub fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join(APP_NAME).join("config.toml");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home)
        .join(".config")
        .join(APP_NAME)
        .join("config.toml")
}

/// Load config from `path`, creating a well-commented default file if it does not exist.
pub fn load_or_create(path: &Path) -> Config {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                warn!(
                    "Failed to create config directory {}: {err}",
                    parent.display()
                );
            }
        }
        match fs::write(path, DEFAULT_CONFIG_TEMPLATE) {
            Ok(()) => info!("Generated default configuration at {}", path.display()),
            Err(err) => warn!(
                "Could not write default config to {}: {err}",
                path.display()
            ),
        }
        return Config::default();
    }

    load_from_path(path).unwrap_or_else(|err| {
        warn!("Failed to parse {}: {err}; using defaults", path.display());
        Config::default()
    })
}

/// Read and deserialize a config file without overwriting it on error.
pub fn load_from_path(path: &Path) -> Result<Config, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("io error: {e}"))?;
    toml::from_str::<Config>(&raw).map_err(|e| format!("toml parse error: {e}"))
}

/// Watch the parent directory of `config_path` via Linux `inotify` so atomic saves
/// (vim/neovim/helix rename-over-target) trigger seamless live hot-reload.
pub fn spawn_config_watcher(
    config_path: PathBuf,
    tx: Sender<AppEvent>,
) -> Option<RecommendedWatcher> {
    let watch_dir = config_path.parent()?.to_path_buf();
    let target_name = config_path.file_name()?.to_os_string();
    let watched_path = config_path.clone();

    let mut last_reload = Instant::now() - Duration::from_secs(1);

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else {
            return;
        };

        let is_relevant_kind = matches!(
            event.kind,
            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Any
        );
        if !is_relevant_kind {
            return;
        }

        let touches_target = event
            .paths
            .iter()
            .any(|p| p.file_name() == Some(target_name.as_os_str()));
        if !touches_target {
            return;
        }

        let now = Instant::now();
        if now.duration_since(last_reload) < Duration::from_millis(120) {
            return;
        }
        last_reload = now;

        match load_from_path(&watched_path) {
            Ok(cfg) => {
                info!("Hot-reloaded configuration from {}", watched_path.display());
                let _ = tx.send(AppEvent::ConfigReloaded(Box::new(cfg)));
            }
            Err(err) => {
                warn!("Ignoring invalid config reload: {err}");
            }
        }
    })
    .ok()?;

    if let Err(err) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        warn!("Failed to watch config dir {}: {err}", watch_dir.display());
        return None;
    }

    debug!("Watching {} for live config reloads", config_path.display());
    Some(watcher)
}

/// Parse `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` hex color strings into `tiny_skia::Color`.
pub fn parse_hex_color(input: &str) -> Option<Color> {
    let hex = input.trim().strip_prefix('#').unwrap_or(input.trim());
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(Color::from_rgba8(r, g, b, 255))
        }
        4 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
            Some(Color::from_rgba8(r, g, b, a))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Color::from_rgba8(r, g, b, 255))
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(Color::from_rgba8(r, g, b, a))
        }
        _ => None,
    }
}

/// Convert a `tiny_skia::Color` with an extra opacity multiplier (`0.0..=1.0`).
#[inline]
pub fn with_alpha(color: Color, factor: f32) -> Color {
    let a = (color.alpha() * factor).clamp(0.0, 1.0);
    Color::from_rgba(color.red(), color.green(), color.blue(), a).unwrap_or(color)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_parses_cleanly() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG_TEMPLATE).expect("valid default TOML");
        assert_eq!(cfg.geometry.compact_width, 236);
        assert_eq!(cfg.brightness.ddcutil_debounce_ms, 150);
        assert_eq!(cfg.animation.preset, AnimationPreset::Snappy);
        assert!(cfg.notifications.enabled);
    }

    #[test]
    fn parse_hex_color_formats() {
        let c6 = parse_hex_color("#7AA2F7").unwrap();
        assert_eq!((c6.red() * 255.0).round() as u8, 0x7A);
        assert_eq!((c6.alpha() * 255.0).round() as u8, 0xFF);

        let c8 = parse_hex_color("#0C0E14EC").unwrap();
        assert_eq!((c8.red() * 255.0).round() as u8, 0x0C);
        assert_eq!((c8.alpha() * 255.0).round() as u8, 0xEC);

        let c3 = parse_hex_color("#F0A").unwrap();
        assert_eq!((c3.red() * 255.0).round() as u8, 0xFF);
        assert_eq!((c3.green() * 255.0).round() as u8, 0x00);
        assert_eq!((c3.blue() * 255.0).round() as u8, 0xAA);

        assert!(parse_hex_color("not-a-color").is_none());
    }
}
