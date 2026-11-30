//! Hyprlock-inspired TOML configuration for `barcrab-lock` (`~/.config/barcrab/lock.toml`,
//! with optional `[lock]` table fallback inside `~/.config/barcrab/config.toml`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tiny_skia::Color;
use tracing::{info, warn};

use crate::config::{default_config_path, parse_hex_color};

/// Default location of the dedicated lockscreen config (`~/.config/barcrab/lock.toml`).
pub fn default_lock_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("barcrab").join("lock.toml")
}

/// Complete configuration schema for `barcrab-lock`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockConfig {
    pub general: LockGeneralConfig,
    pub background: LockBackgroundConfig,
    pub eyes: LockEyesConfig,
    pub clock: LockClockConfig,
    pub date: LockDateConfig,
    pub input_field: LockInputFieldConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockGeneralConfig {
    /// Hide the pointer cursor on production lock surfaces.
    pub hide_cursor: bool,
    /// Grace window in seconds where moving the mouse or pressing a key unlocks immediately.
    pub grace_seconds: u32,
    /// Ignore `Enter` presses when the password buffer is empty.
    pub ignore_empty_input: bool,
    /// PAM service name (automatically falls back to `"login"` if `/etc/pam.d/<service>` is absent).
    pub pam_service: String,
    /// Preferred monitor connector name for the primary UI (`""` = first connected / focused monitor).
    pub primary_output: String,
    /// Show a subtle minimal clock on secondary monitors.
    pub show_clock_on_secondary: bool,
}

impl Default for LockGeneralConfig {
    fn default() -> Self {
        Self {
            hide_cursor: true,
            grace_seconds: 0,
            ignore_empty_input: true,
            pam_service: "barcrab-lock".into(),
            primary_output: String::new(),
            show_clock_on_secondary: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LockBackgroundMode {
    /// Pure solid obsidian fill (zero external capture overhead, default).
    #[default]
    Solid,
    /// Custom wallpaper image (`image_path`) with optional Gaussian-like blur and dim overlay.
    Image,
    /// Live Wayland compositor screenshot (`zwlr_screencopy_manager_v1`) + blur + dim, falling back to `solid`.
    ScreenshotBlur,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockBackgroundConfig {
    pub mode: LockBackgroundMode,
    pub color: String,
    pub image_path: String,
    pub blur_radius: u32,
    pub dim_opacity: f32,
}

impl Default for LockBackgroundConfig {
    fn default() -> Self {
        Self {
            mode: LockBackgroundMode::Solid,
            color: "#0a0a0c".into(),
            image_path: String::new(),
            blur_radius: 18,
            dim_opacity: 0.52,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockEyesConfig {
    pub enabled: bool,
    /// Eye scale factor relative to the compact BarCrab notch eyes (`4.0..=7.0` recommended).
    pub scale: f32,
    /// Snow-white sclera color (default Concept B `#f8faff`).
    pub color: String,
    /// Obsidian feline vertical pupil color (default `#090b10`).
    pub pupil_color: String,
    /// Enable the sneaky-peek behavior when typing pauses with characters in the field.
    pub sneaky_peek: bool,
    /// Delay in milliseconds before the eyes slyly glance back during a typing pause.
    pub sneaky_peek_delay_ms: u64,
}

impl Default for LockEyesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            scale: 5.0,
            color: "#f8faff".into(),
            pupil_color: "#090b10".into(),
            sneaky_peek: true,
            sneaky_peek_delay_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockClockConfig {
    pub enabled: bool,
    pub format: String,
    pub font_size: f32,
    pub color: String,
}

impl Default for LockClockConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            format: "%H:%M".into(),
            font_size: 74.0,
            color: "#f5f5f7".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockDateConfig {
    pub enabled: bool,
    pub format: String,
    pub font_size: f32,
    pub color: String,
}

impl Default for LockDateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            format: "%A, %d %B".into(),
            font_size: 19.0,
            color: "#a1a1aa".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LockInputFieldConfig {
    pub width: f32,
    pub height: f32,
    pub border_radius: f32,
    pub background: String,
    pub border_color: String,
    pub focus_border_color: String,
    pub error_color: String,
    pub dot_color: String,
    pub placeholder: String,
    pub fail_text: String,
    pub caps_lock_warning: bool,
}

impl Default for LockInputFieldConfig {
    fn default() -> Self {
        Self {
            width: 300.0,
            height: 46.0,
            border_radius: 23.0,
            background: "#15151bf0".into(),
            border_color: "#30303d".into(),
            focus_border_color: "#e4e4e7".into(),
            error_color: "#ef4444".into(),
            dot_color: "#f8fafc".into(),
            placeholder: "Password...".into(),
            fail_text: "Wrong password".into(),
            caps_lock_warning: true,
        }
    }
}

/// Pre-parsed color palette for zero-allocation rendering.
#[derive(Debug, Clone, Copy)]
pub struct LockColors {
    pub background: Color,
    pub eye_color: Color,
    pub pupil_color: Color,
    pub clock: Color,
    pub date: Color,
    pub input_bg: Color,
    pub input_border: Color,
    pub input_focus_border: Color,
    pub input_error: Color,
    pub input_dot: Color,
    pub placeholder: Color,
    pub caps_warning: Color,
}

impl LockColors {
    pub fn from_config(cfg: &LockConfig) -> Self {
        Self {
            background: parse_hex_color(&cfg.background.color)
                .unwrap_or_else(|| Color::from_rgba8(10, 10, 12, 255)),
            eye_color: parse_hex_color(&cfg.eyes.color)
                .unwrap_or_else(|| Color::from_rgba8(248, 250, 255, 255)),
            pupil_color: parse_hex_color(&cfg.eyes.pupil_color)
                .unwrap_or_else(|| Color::from_rgba8(9, 11, 16, 255)),
            clock: parse_hex_color(&cfg.clock.color)
                .unwrap_or_else(|| Color::from_rgba8(245, 245, 247, 255)),
            date: parse_hex_color(&cfg.date.color)
                .unwrap_or_else(|| Color::from_rgba8(161, 161, 170, 255)),
            input_bg: parse_hex_color(&cfg.input_field.background)
                .unwrap_or_else(|| Color::from_rgba8(21, 21, 27, 240)),
            input_border: parse_hex_color(&cfg.input_field.border_color)
                .unwrap_or_else(|| Color::from_rgba8(48, 48, 61, 255)),
            input_focus_border: parse_hex_color(&cfg.input_field.focus_border_color)
                .unwrap_or_else(|| Color::from_rgba8(228, 228, 231, 255)),
            input_error: parse_hex_color(&cfg.input_field.error_color)
                .unwrap_or_else(|| Color::from_rgba8(239, 68, 68, 255)),
            input_dot: parse_hex_color(&cfg.input_field.dot_color)
                .unwrap_or_else(|| Color::from_rgba8(248, 250, 252, 255)),
            placeholder: Color::from_rgba8(132, 134, 148, 210),
            caps_warning: Color::from_rgba8(245, 184, 72, 240),
        }
    }
}

/// Optional wrapper for reading a `[lock]` table embedded inside `config.toml`.
#[derive(Debug, Deserialize)]
struct EmbeddedLockWrapper {
    lock: Option<LockConfig>,
}

/// Parse `LockConfig` from a TOML string, clamping numeric fields to safe ranges.
pub fn parse_lock_config_str(raw: &str) -> Result<LockConfig, toml::de::Error> {
    let mut cfg: LockConfig = toml::from_str(raw)?;
    sanitize_lock_config(&mut cfg);
    Ok(cfg)
}

fn sanitize_lock_config(cfg: &mut LockConfig) {
    cfg.background.blur_radius = cfg.background.blur_radius.min(64);
    cfg.background.dim_opacity = cfg.background.dim_opacity.clamp(0.0, 0.95);
    cfg.eyes.scale = cfg.eyes.scale.clamp(2.0, 10.0);
    cfg.eyes.sneaky_peek_delay_ms = cfg.eyes.sneaky_peek_delay_ms.clamp(600, 10_000);
    cfg.clock.font_size = cfg.clock.font_size.clamp(24.0, 160.0);
    cfg.date.font_size = cfg.date.font_size.clamp(11.0, 48.0);
    cfg.input_field.width = cfg.input_field.width.clamp(180.0, 560.0);
    cfg.input_field.height = cfg.input_field.height.clamp(34.0, 72.0);
    cfg.input_field.border_radius = cfg
        .input_field
        .border_radius
        .clamp(6.0, cfg.input_field.height * 0.5);
}

/// Load `lock.toml` (or an explicit `--config` path). If the default `lock.toml` does not exist,
/// checks for an embedded `[lock]` section in `~/.config/barcrab/config.toml` first; otherwise
/// creates `lock.toml` from `DEFAULT_LOCK_CONFIG_TEMPLATE`.
pub fn load_or_create_lock_config(explicit_path: Option<&Path>) -> LockConfig {
    if let Some(path) = explicit_path {
        match fs::read_to_string(path) {
            Ok(raw) => match parse_lock_config_str(&raw) {
                Ok(cfg) => return cfg,
                Err(err) => {
                    warn!(
                        "Failed to parse lock config {}: {err}; falling back to defaults",
                        path.display()
                    );
                    return LockConfig::default();
                }
            },
            Err(err) => {
                warn!(
                    "Failed to read lock config {}: {err}; falling back to defaults",
                    path.display()
                );
                return LockConfig::default();
            }
        }
    }

    let lock_path = default_lock_config_path();
    if lock_path.exists() {
        match fs::read_to_string(&lock_path) {
            Ok(raw) => match parse_lock_config_str(&raw) {
                Ok(cfg) => return cfg,
                Err(err) => {
                    warn!(
                        "Invalid {}: {err}; falling back to defaults",
                        lock_path.display()
                    );
                    return LockConfig::default();
                }
            },
            Err(err) => {
                warn!("Could not read {}: {err}", lock_path.display());
            }
        }
    }

    // Fallback: check optional `[lock]` table in `~/.config/barcrab/config.toml`
    let main_cfg_path = default_config_path();
    if main_cfg_path.exists() {
        if let Ok(raw) = fs::read_to_string(&main_cfg_path) {
            if let Ok(wrapper) = toml::from_str::<EmbeddedLockWrapper>(&raw) {
                if let Some(mut embedded) = wrapper.lock {
                    sanitize_lock_config(&mut embedded);
                    info!(
                        "Loaded [lock] configuration section from {}",
                        main_cfg_path.display()
                    );
                    return embedded;
                }
            }
        }
    }

    // Auto-create default `lock.toml` for easy customization
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::write(&lock_path, DEFAULT_LOCK_CONFIG_TEMPLATE).is_ok() {
        info!(
            "Created default lockscreen config at {}",
            lock_path.display()
        );
    }
    LockConfig::default()
}

pub const DEFAULT_LOCK_CONFIG_TEMPLATE: &str = r##"# BarCrab Lockscreen (`barcrab-lock` / `barcrab lock`)
# Hyprlock-inspired configuration for Wayland (`ext-session-lock-v1`).

[general]
hide_cursor = true
grace_seconds = 0
ignore_empty_input = true
# PAM service under /etc/pam.d/ (automatically falls back to "login" if not installed)
pam_service = "barcrab-lock"
# Optional monitor name (e.g. "DP-1", "eDP-1"); empty = compositor default / first output
primary_output = ""
show_clock_on_secondary = true

[background]
# "solid" | "image" | "screenshot_blur"
mode = "solid"
color = "#0a0a0c"
image_path = ""
blur_radius = 18
dim_opacity = 0.52

[eyes]
enabled = true
scale = 5.0
color = "#f8faff"
pupil_color = "#090b10"
# Eyes slyly glance back when you pause typing, then snap away guiltily on next keypress
sneaky_peek = true
sneaky_peek_delay_ms = 2000

[clock]
enabled = true
format = "%H:%M"
font_size = 74
color = "#f5f5f7"

[date]
enabled = true
format = "%A, %d %B"
font_size = 19
color = "#a1a1aa"

[input_field]
width = 300
height = 46
border_radius = 23
background = "#15151bf0"
border_color = "#30303d"
focus_border_color = "#e4e4e7"
error_color = "#ef4444"
dot_color = "#f8fafc"
placeholder = "Password..."
fail_text = "Wrong password"
caps_lock_warning = true
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_lock_template_parses_cleanly() {
        let cfg = parse_lock_config_str(DEFAULT_LOCK_CONFIG_TEMPLATE)
            .expect("default lock.toml template must parse");
        assert_eq!(cfg, LockConfig::default());
    }

    #[test]
    fn partial_lock_config_uses_defaults_and_clamps_bounds() {
        let raw = r##"
[background]
mode = "screenshot_blur"
blur_radius = 999
dim_opacity = 1.5

[eyes]
scale = 0.5
sneaky_peek_delay_ms = 50

[input_field]
placeholder = "Sifre gir..."
"##;
        let cfg = parse_lock_config_str(raw).expect("partial lock config should parse");
        assert_eq!(cfg.background.mode, LockBackgroundMode::ScreenshotBlur);
        assert_eq!(cfg.background.blur_radius, 64);
        assert!((cfg.background.dim_opacity - 0.95).abs() < 1e-4);
        assert!((cfg.eyes.scale - 2.0).abs() < 1e-4);
        assert_eq!(cfg.eyes.sneaky_peek_delay_ms, 600);
        assert_eq!(cfg.input_field.placeholder, "Sifre gir...");
        assert_eq!(cfg.general.pam_service, "barcrab-lock");
    }

    #[test]
    fn embedded_lock_section_parses_from_main_config() {
        let main_toml = r##"
[geometry]
idle_width = 252

[lock.eyes]
scale = 6.2
sneaky_peek = false
"##;
        let wrapper: EmbeddedLockWrapper = toml::from_str(main_toml).unwrap();
        let lock = wrapper.lock.expect("embedded [lock] should deserialize");
        assert!((lock.eyes.scale - 6.2).abs() < 1e-4);
        assert!(!lock.eyes.sneaky_peek);
        assert_eq!(lock.clock.format, "%H:%M");
    }
}
