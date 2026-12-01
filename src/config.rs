//! Configuration schema, auto-generation & saving of `~/.config/barcrab/config.toml`,
//! minimalist theme presets, color parsing/formatting, and live hot-reload via Linux inotify.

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

/// Curated minimalist monochrome & muted theme presets selectable live inside the Settings tab.
#[derive(Debug, Clone, Copy)]
pub struct ThemePreset {
    pub name: &'static str,
    pub background: &'static str,
    pub background_bottom: &'static str,
    pub border: &'static str,
    pub accent: &'static str,
    pub accent_secondary: &'static str,
    pub text_primary: &'static str,
    pub text_secondary: &'static str,
}

pub const THEME_PRESETS: &[ThemePreset] = &[
    ThemePreset {
        name: "Obsidian",
        background: "#0B0D12EB",
        background_bottom: "#12151DE8",
        border: "#FFFFFF1E",
        accent: "#E2E7F0FF",
        accent_secondary: "#A9B4C7FF",
        text_primary: "#F3F5F9FF",
        text_secondary: "#8D95A5FF",
    },
    ThemePreset {
        name: "Carbon",
        background: "#060709F2",
        background_bottom: "#0D0E12F0",
        border: "#FFFFFF1A",
        accent: "#F2F2F5FF",
        accent_secondary: "#9C9EA8FF",
        text_primary: "#F6F6F8FF",
        text_secondary: "#868892FF",
    },
    ThemePreset {
        name: "Frost",
        background: "#0D1118EB",
        background_bottom: "#141A24E8",
        border: "#D8E4F81F",
        accent: "#B4CBE8FF",
        accent_secondary: "#8AA1BEFF",
        text_primary: "#EEF3FAFF",
        text_secondary: "#8896AAFF",
    },
    ThemePreset {
        name: "Sand",
        background: "#11100EEB",
        background_bottom: "#191714E8",
        border: "#F5EAD81E",
        accent: "#D9C3A3FF",
        accent_secondary: "#A69680FF",
        text_primary: "#F5F1EBFF",
        text_secondary: "#9A9185FF",
    },
    ThemePreset {
        name: "Sage",
        background: "#0C110FEB",
        background_bottom: "#131A17E8",
        border: "#DCEEE51D",
        accent: "#B3CBBFFF",
        accent_secondary: "#859E92FF",
        text_primary: "#EFF5F2FF",
        text_secondary: "#86988FFF",
    },
];

/// Restrained monochrome & muted accent swatches for one-click selection in the Settings tab.
pub const ACCENT_SWATCHES: &[(&str, &str)] = &[
    ("Platinum", "#E2E7F0FF"),
    ("Pure White", "#F4F5F8FF"),
    ("Cool Slate", "#B4CBE8FF"),
    ("Steel Blue", "#8EAAD4FF"),
    ("Muted Sage", "#A7C4B5FF"),
    ("Warm Sand", "#D9C3A3FF"),
    ("Soft Lilac", "#BDB2D6FF"),
    ("Rose Clay", "#D49B9EFF"),
];

/// Well-commented default configuration generated on first launch.
/// Smallest Hub shell that fits the bento grid (Concept A + C).
pub const HUB_MIN_WIDTH: u32 = 520;
pub const HUB_MIN_HEIGHT: u32 = 362;
/// Room the arms + slider pills need on both sides of the Hub shell.
pub const HUB_LIMB_SPAN: u32 = 172;
/// Room the scalloped edge + legs + page tabs need below the Hub shell.
pub const HUB_LEG_SPAN: u32 = 84;

pub const DEFAULT_CONFIG_TEMPLATE: &str = r##"# BarCrab — Ultra-Lightweight Animated Wayland Dynamic Notch
# Edit and save this file (or adjust inside the notch's Settings tab) for live hot-reload.

[appearance]
# Restrained monochrome obsidian surface (#RRGGBBAA or #RRGGBB)
background = "#0B0D12EB"
background_bottom = "#12151DE8"
# Crisp 1px inner rim highlight
border = "#FFFFFF1E"
# Subtle card/pill fill inside the expanded hub
surface_elevated = "#FFFFFF0E"
# Unified primary accent color (used cleanly across workspaces, sliders, progress & OSD)
accent = "#E2E7F0FF"
# Harmonious secondary accent tint
accent_secondary = "#A9B4C7FF"
# Typography colors
text_primary = "#F3F5F9FF"
text_secondary = "#8D95A5FF"
# Font family (supports Nerd Fonts & emoji fallback via cosmic-text)
font_family = "sans-serif"
font_size = 13.0
# Organic bottom corner radius & concave top Bézier wing fillet size (logical px)
corner_radius = 18.0
wing_radius = 14.0

[geometry]
# Compact idle notch dimensions (crab eyes hang below the center, RAM/CPU crab arms below the corners)
compact_width = 286
compact_height = 32
# Expanded Control Hub dimensions (adapts smoothly to active sliders & tabs)
# Hub (crab shell) body; the arms, slider pills and legs hang outside it
expanded_width = 520
expanded_height = 362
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
# Target monitor: connector name ("DP-1", "eDP-1"), "" = compositor default,
# "follow" = jump to the focused monitor (Hyprland/Niri), "all" = mirror the notch on every monitor
output = ""
# Open Expanded Hub on hover after a short dwell delay (click always toggles immediately)
hover_opens_hub = true
hover_open_delay_ms = 240
# Grace delay before collapsing hub after pointer leaves
hub_close_delay_ms = 360
# Right-click horizontal dodge behavior: "away_and_center" (dodge away from cursor, then back to center) or "cycle" (Center -> Right -> Left -> Center)
dodge_mode = "away_and_center"
# Horizontal inset from screen edge when dodged to Left or Right (logical px)
dodge_edge_padding = 20
# Seconds until a dodged notch slides back to center (0 = stay until right-clicked again).
# The countdown pauses while the cursor is over the notch or the spot it would return to.
dodge_return_secs = 8
# Spotlight mouth width (`barcrab ctl launcher`, bind it to Super+Space)
launcher_width = 520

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
max_history = 30
dnd_on_startup = false
urgency_low = "#7B8494FF"
urgency_normal = "#E2E7F0FF"
urgency_critical = "#E06C75FF"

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

# Optional manual DDC/CI external display mapping:
# [[brightness.external_displays]]
# bus = 4
# name = "Dell U2723QE"

[wallpaper]
# "builtin": BarCrab draws the wallpaper itself on every monitor (no swww/hyprpaper needed).
# "external": hand the image to swww / awww / hyprpaper / swaybg or `command` instead.
engine = "builtin"
# Folder scanned lazily when opening the built-in Settings -> Wallpaper picker
directory = "~/Pictures/Wallpapers"
# Last applied wallpaper path (PNG or JPEG)
current = ""
# Placement: "fill" (crop to cover) | "fit" (letterbox) | "center" | "tile"
mode = "fill"
# Transition when the wallpaper changes: "grow" (circle from under the notch) | "fade" | "wipe" | "none"
transition = "grow"
transition_ms = 900
# Letterbox / background colour for "fit" and "center"
fill_color = "#0b0b0d"
# Slideshow: switch to the next image in `directory` every N minutes (0 = off)
slideshow_minutes = 0
# engine = "external" only: custom command template (empty = auto-detect swww / awww / hyprpaper / swaybg)
# Example: "swww img {path} --transition-type grow"
command = ""

[companion]
# Concept D crab eyes: hang below the compact notch, stand up in Hub / Spotlight / notifications
enabled = true
track_cursor = true
blink = true
ask_questions = true
question_interval_secs = 75

[modules]
workspaces = true
# Minimum numbered workspace pills shown on Hyprland (0 = only currently existing workspaces)
min_workspaces = 5
clock = true
clock_format = "%H:%M"
date_format = "%a, %b %d"
media = true
media_equalizer_animate = true
audio = true
audio_visualizer = true
audio_step = 5
tray = true
network = true
battery = true
low_battery_threshold = 20
telemetry = true
osd_timeout_ms = 1800

[tools]
# Clipboard ring: last 25 text copies, kept in RAM only (ext/wlr data-control)
clipboard = true
# Pomodoro focus / break lengths in minutes (`barcrab ctl timer pomodoro`)
pomodoro_minutes = 25
break_minutes = 5
# Default caffeine duration in minutes for `barcrab ctl caffeine` (0 = until toggled off)
caffeine_minutes = 0
# Chameleon: tint accent + surface from the current wallpaper (default: monochrome)
chameleon = false
# MPRIS album art (file:// directly, http(s):// via curl when installed)
album_art = true
# Widen the compact notch with cover + title while music plays
now_playing_morph = true
"##;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub appearance: AppearanceConfig,
    pub geometry: GeometryConfig,
    pub animation: AnimationConfig,
    pub notifications: NotificationsConfig,
    pub brightness: BrightnessConfig,
    pub wallpaper: WallpaperConfig,
    pub companion: CompanionConfig,
    pub modules: ModulesConfig,
    pub tools: ToolsConfig,
}

/// Quick tools: Caffeine (idle inhibit), Pomodoro / countdown, clipboard ring,
/// Chameleon wallpaper theme and album art.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolsConfig {
    /// Clipboard ring (last 25 text copies, RAM only) via ext/wlr data-control.
    pub clipboard: bool,
    /// Pomodoro focus length (minutes).
    pub pomodoro_minutes: u32,
    /// Pomodoro break length (minutes).
    pub break_minutes: u32,
    /// Default caffeine duration when toggled without an argument (0 = until turned off).
    pub caffeine_minutes: u32,
    /// Derive accent + surface tint from the current wallpaper (opt-in; default monochrome).
    pub chameleon: bool,
    /// Show MPRIS album art (`file://` read directly, `http(s)://` via `curl` if installed).
    pub album_art: bool,
    /// Widen the compact notch with cover + title while music plays.
    pub now_playing_morph: bool,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            clipboard: true,
            pomodoro_minutes: 25,
            break_minutes: 5,
            caffeine_minutes: 0,
            chameleon: false,
            album_art: true,
            now_playing_morph: true,
        }
    }
}

impl Config {
    /// Persist the current configuration cleanly to `path`.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| format!("toml encode error: {e}"))?;
        let header =
            "# BarCrab Configuration (auto-saved from Settings; supports live hot-reload)\n\n";
        fs::write(path, format!("{header}{body}")).map_err(|e| format!("write error: {e}"))
    }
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
            background: "#0B0D12EB".into(),
            background_bottom: "#12151DE8".into(),
            border: "#FFFFFF1E".into(),
            surface_elevated: "#FFFFFF0E".into(),
            accent: "#E2E7F0FF".into(),
            accent_secondary: "#A9B4C7FF".into(),
            text_primary: "#F3F5F9FF".into(),
            text_secondary: "#8D95A5FF".into(),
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
    /// Linear blend between two themes (`t = 0` → `self`, `t = 1` → `other`).
    pub fn lerp(&self, other: &Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: Color, b: Color| {
            Color::from_rgba(
                a.red() + (b.red() - a.red()) * t,
                a.green() + (b.green() - a.green()) * t,
                a.blue() + (b.blue() - a.blue()) * t,
                a.alpha() + (b.alpha() - a.alpha()) * t,
            )
            .unwrap_or(a)
        };
        Self {
            background: mix(self.background, other.background),
            background_bottom: mix(self.background_bottom, other.background_bottom),
            border: mix(self.border, other.border),
            surface_elevated: mix(self.surface_elevated, other.surface_elevated),
            accent: mix(self.accent, other.accent),
            accent_secondary: mix(self.accent_secondary, other.accent_secondary),
            text_primary: mix(self.text_primary, other.text_primary),
            text_secondary: mix(self.text_secondary, other.text_secondary),
            urgency_low: mix(self.urgency_low, other.urgency_low),
            urgency_normal: mix(self.urgency_normal, other.urgency_normal),
            urgency_critical: mix(self.urgency_critical, other.urgency_critical),
        }
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self {
            background: parse_hex_color(&cfg.appearance.background)
                .unwrap_or_else(|| Color::from_rgba8(11, 13, 18, 235)),
            background_bottom: parse_hex_color(&cfg.appearance.background_bottom)
                .unwrap_or_else(|| Color::from_rgba8(18, 21, 29, 232)),
            border: parse_hex_color(&cfg.appearance.border)
                .unwrap_or_else(|| Color::from_rgba8(255, 255, 255, 30)),
            surface_elevated: parse_hex_color(&cfg.appearance.surface_elevated)
                .unwrap_or_else(|| Color::from_rgba8(255, 255, 255, 14)),
            accent: parse_hex_color(&cfg.appearance.accent)
                .unwrap_or_else(|| Color::from_rgba8(226, 231, 240, 255)),
            accent_secondary: parse_hex_color(&cfg.appearance.accent_secondary)
                .unwrap_or_else(|| Color::from_rgba8(169, 180, 199, 255)),
            text_primary: parse_hex_color(&cfg.appearance.text_primary)
                .unwrap_or_else(|| Color::from_rgba8(243, 245, 249, 255)),
            text_secondary: parse_hex_color(&cfg.appearance.text_secondary)
                .unwrap_or_else(|| Color::from_rgba8(141, 149, 165, 255)),
            urgency_low: parse_hex_color(&cfg.notifications.urgency_low)
                .unwrap_or_else(|| Color::from_rgba8(123, 132, 148, 255)),
            urgency_normal: parse_hex_color(&cfg.notifications.urgency_normal)
                .unwrap_or_else(|| Color::from_rgba8(226, 231, 240, 255)),
            urgency_critical: parse_hex_color(&cfg.notifications.urgency_critical)
                .unwrap_or_else(|| Color::from_rgba8(224, 108, 117, 255)),
        }
    }
}

/// Right-click horizontal dodge policy for the top-edge notch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DodgeMode {
    /// Center -> away from cursor (Left or Right), then right-click again -> Center.
    #[default]
    AwayAndCenter,
    /// Deterministic cycle: Center -> Right -> Left -> Center.
    Cycle,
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
    pub dodge_mode: DodgeMode,
    pub dodge_edge_padding: u32,
    pub dodge_return_secs: u32,
    /// Spotlight mouth width (logical px).
    pub launcher_width: u32,
}

impl Default for GeometryConfig {
    fn default() -> Self {
        Self {
            compact_width: 286,
            compact_height: 32,
            expanded_width: 520,
            expanded_height: 362,
            notification_width: 368,
            notification_height: 96,
            osd_width: 276,
            osd_height: 46,
            exclusive_zone: 0,
            layer: "top".into(),
            output: String::new(),
            hover_opens_hub: true,
            hover_open_delay_ms: 240,
            hub_close_delay_ms: 360,
            dodge_mode: DodgeMode::AwayAndCenter,
            dodge_edge_padding: 20,
            dodge_return_secs: 8,
            launcher_width: 520,
        }
    }
}

impl GeometryConfig {
    /// Compute the fixed transparent Wayland layer canvas dimensions large enough
    /// to accommodate every notch state, wings, overshoot, and soft outer shadow.
    /// Hub shell width: never narrower than the bento grid needs.
    pub fn hub_width(&self) -> u32 {
        self.expanded_width.clamp(HUB_MIN_WIDTH, 760)
    }

    /// Hub shell height: never shorter than the bento grid needs.
    pub fn hub_height(&self) -> u32 {
        self.expanded_height.clamp(HUB_MIN_HEIGHT, 470)
    }

    pub fn canvas_size(&self, wing_radius: f32) -> (u32, u32) {
        let max_w = self
            .compact_width
            .max(self.hub_width() + HUB_LIMB_SPAN)
            .max(self.notification_width)
            .max(self.osd_width)
            .max(self.launcher_width.clamp(360, 720));
        let max_h = self
            .compact_height
            .max(self.expanded_height + 150)
            .max(self.hub_height() + HUB_LEG_SPAN)
            .max(self.notification_height)
            .max(self.osd_height);

        let wing_pad = (wing_radius.ceil() as u32) * 2;
        let width = (max_w + wing_pad + 64).clamp(520, 1000);
        let height = (max_h + 36).clamp(340, 580);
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
    pub max_history: usize,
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
            max_history: 30,
            dnd_on_startup: false,
            urgency_low: "#7B8494FF".into(),
            urgency_normal: "#E2E7F0FF".into(),
            urgency_critical: "#E06C75FF".into(),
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
pub struct WallpaperConfig {
    pub engine: String,
    pub directory: String,
    pub current: String,
    pub mode: String,
    pub transition: String,
    pub transition_ms: u32,
    pub fill_color: String,
    pub slideshow_minutes: u32,
    pub command: String,
}

impl WallpaperConfig {
    /// Is the built-in engine (not swww / hyprpaper / swaybg) in charge?
    pub fn builtin(&self) -> bool {
        !self.engine.trim().eq_ignore_ascii_case("external")
    }
}

impl Default for WallpaperConfig {
    fn default() -> Self {
        Self {
            engine: "builtin".into(),
            directory: "~/Pictures/Wallpapers".into(),
            current: String::new(),
            mode: "fill".into(),
            transition: "grow".into(),
            transition_ms: 900,
            fill_color: "#0b0b0d".into(),
            slideshow_minutes: 0,
            command: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct CompanionConfig {
    pub enabled: bool,
    pub track_cursor: bool,
    pub blink: bool,
    pub ask_questions: bool,
    pub question_interval_secs: u64,
}

impl Default for CompanionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            track_cursor: true,
            blink: true,
            ask_questions: true,
            question_interval_secs: 75,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ModulesConfig {
    pub workspaces: bool,
    pub min_workspaces: u8,
    pub clock: bool,
    pub clock_format: String,
    pub date_format: String,
    pub media: bool,
    pub media_equalizer_animate: bool,
    pub audio: bool,
    pub audio_visualizer: bool,
    pub audio_step: i32,
    pub tray: bool,
    pub network: bool,
    pub battery: bool,
    pub low_battery_threshold: u8,
    pub telemetry: bool,
    pub osd_timeout_ms: u64,
}

impl Default for ModulesConfig {
    fn default() -> Self {
        Self {
            workspaces: true,
            min_workspaces: 5,
            clock: true,
            clock_format: "%H:%M".into(),
            date_format: "%a, %b %d".into(),
            media: true,
            media_equalizer_animate: true,
            audio: true,
            audio_visualizer: true,
            audio_step: 5,
            tray: true,
            network: true,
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

/// Format a `tiny_skia::Color` as `#RRGGBBAA` uppercase hex.
pub fn format_hex_color(c: Color) -> String {
    let r = (c.red() * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (c.green() * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (c.blue() * 255.0).round().clamp(0.0, 255.0) as u8;
    let a = (c.alpha() * 255.0).round().clamp(0.0, 255.0) as u8;
    format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
}

/// Convert HSV (`h` in `0..=1`, `s` in `0..=1`, `v` in `0..=1`) to an opaque `tiny_skia::Color`.
pub fn hsv_to_color(h: f32, s: f32, v: f32) -> Color {
    let h6 = (h.rem_euclid(1.0)) * 6.0;
    let c = v * s;
    let x = c * (1.0 - ((h6 % 2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h6 as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    Color::from_rgba(
        (r + m).clamp(0.0, 1.0),
        (g + m).clamp(0.0, 1.0),
        (b + m).clamp(0.0, 1.0),
        1.0,
    )
    .unwrap_or(Color::WHITE)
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
        assert_eq!(cfg.geometry.compact_width, 286);
        assert_eq!(cfg.brightness.ddcutil_debounce_ms, 150);
        assert_eq!(cfg.animation.preset, AnimationPreset::Snappy);
        assert!(cfg.notifications.enabled);
        assert!(cfg.companion.enabled);
        assert!(cfg.modules.tray);
        assert!(cfg.modules.audio_visualizer);
        assert_eq!(cfg.wallpaper.directory, "~/Pictures/Wallpapers");
    }

    #[test]
    fn parse_and_format_hex_color_roundtrip() {
        let c8 = parse_hex_color("#0B0D12EB").unwrap();
        assert_eq!(format_hex_color(c8), "#0B0D12EB");
        assert!(parse_hex_color("not-a-color").is_none());
    }
}
