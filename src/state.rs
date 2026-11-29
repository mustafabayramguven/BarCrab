//! Notch state machine, multi-tab Expanded Hub (`Controls` | `Network` | `Settings`),
//! spring animation bank, hit-test registry, and slider drag state.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::Local;

use crate::config::{
    format_hex_color, hsv_to_color, parse_hex_color, AnimationPreset, Config, ThemeColors,
    ACCENT_SWATCHES, THEME_PRESETS,
};
use crate::event::{
    BatteryState, ExternalDisplayState, MediaState, NetworkState, NotificationItem,
    TelemetrySnapshot, WorkspaceInfo,
};
use crate::physics::{Spring, SpringParams};
use crate::render::notch::NotchGeometry;

/// Logical floating-point rectangle used for layout and hit-testing.
#[derive(Debug, Clone, Copy)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

/// Active tab inside `NotchMode::ExpandedHub`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HubTab {
    #[default]
    Controls,
    Network,
    Settings,
}

/// Interactive controls exposed by the current notch layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitAction {
    Workspace(i64),
    SelectTab(HubTab),
    ToggleDnd,
    MediaPrev,
    MediaPlayPause,
    MediaNext,
    AudioMute,
    AudioMicMute,
    AudioCycleSink,
    AudioSlider { x: f32, w: f32 },
    InternalBrightnessSlider { x: f32, w: f32 },
    ExternalBrightnessSlider { bus: u8, x: f32, w: f32 },
    KbdBacklightLevel { level: u32 },
    KbdBacklightSlider { x: f32, w: f32 },
    // Network tab actions
    WifiToggle,
    BluetoothToggle,
    WifiRescan,
    WifiConnect(usize),
    // Settings tab actions (Theme, Accent color, Opacity, Animation, Wallpaper)
    ApplyThemePreset(usize),
    SelectAccentSwatch(usize),
    AccentHueSlider { x: f32, w: f32 },
    BgOpacitySlider { x: f32, w: f32 },
    SetAnimPreset(AnimationPreset),
    WallpaperPrev,
    WallpaperNext,
    WallpaperBrowse,
    WallpaperSelect(usize),
    // Notification
    NotificationPrimary,
}

/// Registered interactive hit region populated during frame layout.
#[derive(Debug, Clone, Copy)]
pub struct HitRegion {
    pub rect: RectF,
    pub action: HitAction,
}

/// Active pointer drag target for smooth continuous slider dragging.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DragTarget {
    Audio { x: f32, w: f32 },
    InternalBrightness { x: f32, w: f32 },
    ExternalBrightness { bus: u8, x: f32, w: f32 },
    KbdBacklight { x: f32, w: f32 },
    AccentHue { x: f32, w: f32 },
    BgOpacity { x: f32, w: f32 },
}

/// Transient OSD display payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsdKind {
    Audio { volume: u8, muted: bool },
    InternalBrightness { percent: u8 },
    ExternalBrightness { bus: u8, name: String, percent: u8 },
    KeyboardBacklight { level: u32, max: u32 },
}

/// Top-level Notch visual mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotchMode {
    Idle,
    Notification,
    ExpandedHub,
    TransientOsd(OsdKind),
}

/// Internal display backlight state.
#[derive(Debug, Clone)]
pub struct InternalBacklightState {
    pub device: String,
    pub percent: u8,
    pub raw: u32,
    pub max: u32,
}

/// Keyboard backlight state (discrete or continuous).
#[derive(Debug, Clone, Copy)]
pub struct KbdBacklightState {
    pub level: u32,
    pub max: u32,
}

impl KbdBacklightState {
    pub fn normalized(&self) -> f32 {
        if self.max == 0 {
            0.0
        } else {
            (self.level as f32 / self.max as f32).clamp(0.0, 1.0)
        }
    }

    pub fn is_discrete(&self) -> bool {
        self.max > 0 && self.max <= 10
    }
}

/// All spring-driven visual properties of the notch.
pub struct NotchSprings {
    pub width: Spring,
    pub height: Spring,
    pub corner_radius: Spring,
    pub wing_radius: Spring,
    pub compact_opacity: Spring,
    pub hub_opacity: Spring,
    pub notif_opacity: Spring,
    pub osd_opacity: Spring,
    pub hover: Spring,
    pub volume: Spring,
    pub internal_brightness: Spring,
    pub kbd_backlight: Spring,
    pub media_progress: Spring,
    pub osd_value: Spring,
    pub external_brightness: Vec<(u8, Spring)>,
}

impl NotchSprings {
    pub fn new(cfg: &Config) -> Self {
        let params = SpringParams::from_config(&cfg.animation);
        let brisk = params.brisk();
        let crit = params.crit_damped();

        Self {
            width: Spring::new(cfg.geometry.compact_width as f32, params),
            height: Spring::new(cfg.geometry.compact_height as f32, params),
            corner_radius: Spring::new(cfg.appearance.corner_radius, params),
            wing_radius: Spring::new(cfg.appearance.wing_radius, params),
            compact_opacity: Spring::normalized(1.0, crit),
            hub_opacity: Spring::normalized(0.0, crit),
            notif_opacity: Spring::normalized(0.0, crit),
            osd_opacity: Spring::normalized(0.0, crit),
            hover: Spring::normalized(0.0, brisk),
            volume: Spring::normalized(0.5, brisk),
            internal_brightness: Spring::normalized(0.7, brisk),
            kbd_backlight: Spring::normalized(0.0, brisk),
            media_progress: Spring::normalized(0.0, brisk),
            osd_value: Spring::normalized(0.0, brisk),
            external_brightness: Vec::new(),
        }
    }

    pub fn apply_config_params(&mut self, cfg: &Config) {
        let params = SpringParams::from_config(&cfg.animation);
        let brisk = params.brisk();
        let crit = params.crit_damped();

        self.width.set_params(params);
        self.height.set_params(params);
        self.corner_radius.set_params(params);
        self.wing_radius.set_params(params);
        self.compact_opacity.set_params(crit);
        self.hub_opacity.set_params(crit);
        self.notif_opacity.set_params(crit);
        self.osd_opacity.set_params(crit);
        self.hover.set_params(brisk);
        self.volume.set_params(brisk);
        self.internal_brightness.set_params(brisk);
        self.kbd_backlight.set_params(brisk);
        self.media_progress.set_params(brisk);
        self.osd_value.set_params(brisk);
        for (_, sp) in &mut self.external_brightness {
            sp.set_params(brisk);
        }
    }

    /// Advance all springs by `dt` seconds. Returns `true` if any spring is still moving.
    pub fn advance(&mut self, dt: f32) -> bool {
        let mut moving = false;
        moving |= self.width.advance(dt);
        moving |= self.height.advance(dt);
        moving |= self.corner_radius.advance(dt);
        moving |= self.wing_radius.advance(dt);
        moving |= self.compact_opacity.advance(dt);
        moving |= self.hub_opacity.advance(dt);
        moving |= self.notif_opacity.advance(dt);
        moving |= self.osd_opacity.advance(dt);
        moving |= self.hover.advance(dt);
        moving |= self.volume.advance(dt);
        moving |= self.internal_brightness.advance(dt);
        moving |= self.kbd_backlight.advance(dt);
        moving |= self.media_progress.advance(dt);
        moving |= self.osd_value.advance(dt);
        for (_, sp) in &mut self.external_brightness {
            moving |= sp.advance(dt);
        }
        moving
    }

    pub fn is_moving(&self) -> bool {
        self.width.is_moving()
            || self.height.is_moving()
            || self.corner_radius.is_moving()
            || self.wing_radius.is_moving()
            || self.compact_opacity.is_moving()
            || self.hub_opacity.is_moving()
            || self.notif_opacity.is_moving()
            || self.osd_opacity.is_moving()
            || self.hover.is_moving()
            || self.volume.is_moving()
            || self.internal_brightness.is_moving()
            || self.kbd_backlight.is_moving()
            || self.media_progress.is_moving()
            || self.osd_value.is_moving()
            || self.external_brightness.iter().any(|(_, s)| s.is_moving())
    }

    pub fn external_value(&self, bus: u8, fallback_percent: u8) -> f32 {
        self.external_brightness
            .iter()
            .find(|(b, _)| *b == bus)
            .map(|(_, s)| s.unit_clamped())
            .unwrap_or(fallback_percent as f32 / 100.0)
    }

    pub fn set_external_target(&mut self, bus: u8, percent: u8, cfg: &Config) {
        let norm = (percent as f32 / 100.0).clamp(0.0, 1.0);
        if let Some((_, sp)) = self.external_brightness.iter_mut().find(|(b, _)| *b == bus) {
            sp.set_target(norm);
        } else {
            let brisk = SpringParams::from_config(&cfg.animation).brisk();
            self.external_brightness
                .push((bus, Spring::normalized(norm, brisk)));
        }
    }
}

/// Complete application state read by the renderer and updated by events.
pub struct NotchState {
    pub config: Config,
    pub colors: ThemeColors,
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub mode: NotchMode,
    pub hub_tab: HubTab,
    pub springs: NotchSprings,

    // Pointer & interaction state
    pub pointer_inside: bool,
    pub pointer_pos: (f32, f32),
    pub hovered_action: Option<HitAction>,
    pub drag_target: Option<DragTarget>,
    pub hit_regions: Vec<HitRegion>,

    // Compositor & desktop state
    pub workspaces: Vec<WorkspaceInfo>,
    pub active_window: String,
    pub focused_output: String,

    // Clock strings updated on minute/second timer ticks
    pub clock_text: String,
    pub date_text: String,

    // Media / Audio / Battery / Network / Telemetry
    pub media: MediaState,
    pub audio_available: bool,
    pub audio_volume: u8,
    pub audio_muted: bool,
    pub audio_mic_muted: bool,
    pub audio_sink_label: String,
    pub battery: BatteryState,
    pub network: NetworkState,
    pub telemetry: TelemetrySnapshot,

    // Brightness & lighting
    pub internal_backlight: Option<InternalBacklightState>,
    pub external_displays: Vec<ExternalDisplayState>,
    pub kbd_backlight: Option<KbdBacklightState>,

    // Settings tab live state (color tint, background opacity, wallpapers)
    pub accent_hue: f32,
    pub bg_opacity: f32,
    pub wallpaper_dir: String,
    pub wallpapers: Vec<PathBuf>,
    pub wallpaper_page: usize,
    pub wallpaper_status: String,

    // Notifications & Do Not Disturb
    pub dnd: bool,
    pub active_notification: Option<NotificationItem>,
    pub notification_queue: VecDeque<NotificationItem>,
    pub notification_shown_at: Option<Instant>,
    pub notification_duration: Option<Duration>,
    pub notification_remaining_on_pause: Option<Duration>,

    // Last OSD displayed (retained during fade-out so content doesn't vanish abruptly)
    pub last_osd: Option<OsdKind>,
    pub osd_shown_at: Option<Instant>,

    // Mini equalizer phase (only advances while playing & visible)
    pub equalizer_phase: f32,
}

impl NotchState {
    pub fn new(config: Config) -> Self {
        let colors = ThemeColors::from_config(&config);
        let (canvas_width, canvas_height) =
            config.geometry.canvas_size(config.appearance.wing_radius);
        let springs = NotchSprings::new(&config);
        let dnd = config.notifications.dnd_on_startup;
        let bg_opacity = colors.background.alpha().clamp(0.45, 1.0);
        let wallpaper_dir = config.wallpaper.directory.clone();

        let mut state = Self {
            config,
            colors,
            canvas_width,
            canvas_height,
            mode: NotchMode::Idle,
            hub_tab: HubTab::Controls,
            springs,
            pointer_inside: false,
            pointer_pos: (0.0, 0.0),
            hovered_action: None,
            drag_target: None,
            hit_regions: Vec::with_capacity(48),
            workspaces: Vec::new(),
            active_window: String::new(),
            focused_output: String::new(),
            clock_text: String::new(),
            date_text: String::new(),
            media: MediaState::default(),
            audio_available: false,
            audio_volume: 50,
            audio_muted: false,
            audio_mic_muted: false,
            audio_sink_label: "Speakers".into(),
            battery: BatteryState::default(),
            network: NetworkState::default(),
            telemetry: TelemetrySnapshot::default(),
            internal_backlight: None,
            external_displays: Vec::new(),
            kbd_backlight: None,
            accent_hue: 0.60,
            bg_opacity,
            wallpaper_dir,
            wallpapers: Vec::new(),
            wallpaper_page: 0,
            wallpaper_status: String::new(),
            dnd,
            active_notification: None,
            notification_queue: VecDeque::new(),
            notification_shown_at: None,
            notification_duration: None,
            notification_remaining_on_pause: None,
            last_osd: None,
            osd_shown_at: None,
            equalizer_phase: 0.0,
        };
        state.refresh_clock();
        state.sync_spring_targets();
        state
    }

    /// Update cached formatted clock & date strings from wall clock.
    pub fn refresh_clock(&mut self) {
        let now = Local::now();
        self.clock_text = now.format(&self.config.modules.clock_format).to_string();
        self.date_text = now.format(&self.config.modules.date_format).to_string();
    }

    /// Apply a freshly hot-reloaded configuration with smooth spring transitions.
    pub fn apply_config(&mut self, cfg: Config) {
        self.colors = ThemeColors::from_config(&cfg);
        self.bg_opacity = self.colors.background.alpha().clamp(0.45, 1.0);
        self.springs.apply_config_params(&cfg);
        self.config = cfg;
        self.refresh_clock();
        self.sync_spring_targets();
    }

    /// Apply one of the curated minimalist `THEME_PRESETS` live.
    pub fn apply_theme_preset(&mut self, index: usize) {
        let Some(p) = THEME_PRESETS.get(index) else {
            return;
        };
        self.config.appearance.background = p.background.into();
        self.config.appearance.background_bottom = p.background_bottom.into();
        self.config.appearance.border = p.border.into();
        self.config.appearance.accent = p.accent.into();
        self.config.appearance.accent_secondary = p.accent_secondary.into();
        self.config.appearance.text_primary = p.text_primary.into();
        self.config.appearance.text_secondary = p.text_secondary.into();
        self.config.notifications.urgency_normal = p.accent.into();
        self.colors = ThemeColors::from_config(&self.config);
        self.bg_opacity = self.colors.background.alpha().clamp(0.45, 1.0);
    }

    /// Apply one of the curated `ACCENT_SWATCHES` live.
    pub fn apply_accent_swatch(&mut self, index: usize) {
        let Some((_, hex)) = ACCENT_SWATCHES.get(index) else {
            return;
        };
        self.set_accent_hex(hex);
    }

    /// Set a muted/refined custom accent from Hue slider (`0.0..=1.0`).
    pub fn set_accent_from_hue(&mut self, hue: f32) {
        self.accent_hue = hue.clamp(0.0, 1.0);
        // Restrained saturation (0.34) + crisp luminance (0.90) keeps the UI classy, never garish!
        let col = hsv_to_color(self.accent_hue, 0.34, 0.90);
        let hex = format_hex_color(col);
        self.set_accent_hex(&hex);
    }

    fn set_accent_hex(&mut self, hex: &str) {
        self.config.appearance.accent = hex.to_string();
        self.config.notifications.urgency_normal = hex.to_string();
        if let Some(c) = parse_hex_color(hex) {
            // Derive harmonious slightly muted secondary tint from primary accent
            let sec =
                tiny_skia::Color::from_rgba(c.red() * 0.78, c.green() * 0.78, c.blue() * 0.78, 1.0)
                    .unwrap_or(c);
            self.config.appearance.accent_secondary = format_hex_color(sec);
        }
        self.colors = ThemeColors::from_config(&self.config);
    }

    /// Adjust notch background opacity live (`0.45..=1.0`).
    pub fn set_background_opacity(&mut self, opacity: f32) {
        let a = opacity.clamp(0.45, 1.0);
        self.bg_opacity = a;
        let bg = self.colors.background;
        let bg_b = self.colors.background_bottom;
        let top_new = tiny_skia::Color::from_rgba(bg.red(), bg.green(), bg.blue(), a).unwrap_or(bg);
        let bot_new = tiny_skia::Color::from_rgba(
            bg_b.red(),
            bg_b.green(),
            bg_b.blue(),
            (a - 0.02).clamp(0.42, 1.0),
        )
        .unwrap_or(bg_b);
        self.config.appearance.background = format_hex_color(top_new);
        self.config.appearance.background_bottom = format_hex_color(bot_new);
        self.colors = ThemeColors::from_config(&self.config);
    }

    /// Current animated notch silhouette in logical surface coordinates.
    pub fn current_geometry(&self) -> NotchGeometry {
        NotchGeometry {
            center_x: self.canvas_width as f32 * 0.5,
            width: self
                .springs
                .width
                .current
                .clamp(96.0, self.canvas_width as f32 - 36.0),
            height: self
                .springs
                .height
                .current
                .clamp(22.0, self.canvas_height as f32 - 12.0),
            corner_radius: self.springs.corner_radius.current,
            wing_radius: self.springs.wing_radius.current,
        }
    }

    /// Compute the adaptive height required by `ExpandedHub` for the currently active tab.
    pub fn compute_expanded_height(&self) -> f32 {
        let max_allowed = (self.canvas_height as f32 - 18.0).max(160.0);
        let h = match self.hub_tab {
            HubTab::Controls => {
                let mut h = 12.0; // top pad
                h += 28.0; // header (workspaces + clock + DND)
                h += 28.0; // segmented hub tab bar

                if self.config.modules.media && self.media.active {
                    h += 58.0;
                }

                let mut control_rows = 0usize;
                if self.config.modules.audio && self.audio_available {
                    control_rows += 1;
                }
                if self.config.brightness.enable_internal && self.internal_backlight.is_some() {
                    control_rows += 1;
                }
                if self.config.brightness.enable_ddcutil {
                    control_rows += self.external_displays.len().min(3);
                }
                if self.config.brightness.enable_kbd_backlight && self.kbd_backlight.is_some() {
                    control_rows += 1;
                }

                if control_rows > 0 {
                    h += 6.0 + (control_rows as f32) * 28.0;
                }

                // Quick audio devices strip (Mic mute + Output sink switcher) when audio available
                if self.config.modules.audio && self.audio_available {
                    h += 28.0;
                }

                // System telemetry + live network speed strip (CPU | RAM | NET)
                if self.config.modules.telemetry || self.config.modules.network {
                    h += 44.0;
                }

                // Footer (Date + Active Window + Battery)
                h += 28.0 + 10.0;
                h
            }
            HubTab::Network => {
                // Header (28) + Tabs (28) + Connection status card (54) + Toggles row (30)
                // + Wi-Fi list (up to 5 rows * 25 = 125) + bottom pad
                let rows = self.network.wifi_networks.len().clamp(1, 5) as f32;
                12.0 + 28.0 + 28.0 + 58.0 + 32.0 + rows * 26.0 + 18.0
            }
            HubTab::Settings => {
                // Header (28) + Tabs (28) + Themes (42) + Swatches + Hue + Opacity (84)
                // + Motion preset (30) + Wallpaper picker (94) + pad
                12.0 + 28.0 + 28.0 + 42.0 + 82.0 + 32.0 + 96.0 + 16.0
            }
        };

        h.clamp(196.0, max_allowed)
    }

    /// Compute dynamic compact width taking active contextual pills into account.
    pub fn compute_compact_width(&self) -> f32 {
        let base = self.config.geometry.compact_width as f32;
        let mut extra = 0.0_f32;
        if self.config.modules.workspaces && self.workspaces.len() > 5 {
            extra += ((self.workspaces.len().min(9) - 5) as f32) * 14.0;
        }
        if self.config.modules.media && self.media.active {
            extra += 26.0;
        }
        if self.audio_available && (self.audio_muted || self.audio_mic_muted) {
            extra += 20.0;
        }
        if self.config.modules.network && !self.network.connected && self.network.nmcli_available {
            extra += 18.0;
        }
        if self.show_low_battery_pill() {
            extra += 42.0;
        }
        if self.dnd {
            extra += 20.0;
        }
        let hover_boost = if matches!(self.mode, NotchMode::Idle) && self.pointer_inside {
            14.0
        } else {
            0.0
        };
        (base + extra + hover_boost).min(self.canvas_width as f32 - 56.0)
    }

    pub fn show_low_battery_pill(&self) -> bool {
        self.config.modules.battery
            && self.battery.present
            && !self.battery.charging
            && self.battery.percent <= self.config.modules.low_battery_threshold
    }

    /// Recompute spring targets from the current `NotchMode`, active tab, and hover state.
    pub fn sync_spring_targets(&mut self) {
        let g = &self.config.geometry;
        let a = &self.config.appearance;

        let (tw, th, tr, twing) = match &self.mode {
            NotchMode::Idle => {
                let hover_h = if self.pointer_inside { 2.0 } else { 0.0 };
                (
                    self.compute_compact_width(),
                    g.compact_height as f32 + hover_h,
                    a.corner_radius.min(g.compact_height as f32 * 0.5),
                    a.wing_radius,
                )
            }
            NotchMode::ExpandedHub => (
                g.expanded_width as f32,
                self.compute_expanded_height(),
                (a.corner_radius + 4.0).min(26.0),
                a.wing_radius,
            ),
            NotchMode::Notification => (
                g.notification_width as f32,
                g.notification_height as f32,
                (a.corner_radius + 2.0).min(24.0),
                a.wing_radius,
            ),
            NotchMode::TransientOsd(_) => (
                g.osd_width as f32,
                g.osd_height as f32,
                a.corner_radius.min(g.osd_height as f32 * 0.5),
                a.wing_radius,
            ),
        };

        self.springs.width.set_target(tw);
        self.springs.height.set_target(th);
        self.springs.corner_radius.set_target(tr);
        self.springs.wing_radius.set_target(twing);
        self.springs
            .hover
            .set_target(if self.pointer_inside { 1.0 } else { 0.0 });

        self.springs
            .compact_opacity
            .set_target(if matches!(self.mode, NotchMode::Idle) {
                1.0
            } else {
                0.0
            });
        self.springs
            .hub_opacity
            .set_target(if matches!(self.mode, NotchMode::ExpandedHub) {
                1.0
            } else {
                0.0
            });
        self.springs
            .notif_opacity
            .set_target(if matches!(self.mode, NotchMode::Notification) {
                1.0
            } else {
                0.0
            });
        self.springs
            .osd_opacity
            .set_target(if matches!(self.mode, NotchMode::TransientOsd(_)) {
                1.0
            } else {
                0.0
            });
    }

    /// Switch the active Expanded Hub tab with smooth height morphing.
    pub fn set_hub_tab(&mut self, tab: HubTab) {
        if self.hub_tab != tab {
            self.hub_tab = tab;
            self.drag_target = None;
            self.sync_spring_targets();
        }
    }

    /// Transition cleanly into a new mode.
    pub fn set_mode(&mut self, mode: NotchMode) {
        if self.mode == mode {
            self.sync_spring_targets();
            return;
        }
        if let NotchMode::TransientOsd(ref osd) = mode {
            self.last_osd = Some(osd.clone());
            self.osd_shown_at = Some(Instant::now());
            self.springs.osd_value.set_target(osd_normalized_value(osd));
        }
        self.mode = mode;
        self.sync_spring_targets();
    }

    /// Show or refresh a transient OSD pill unless the Expanded Hub is already open.
    pub fn trigger_osd(&mut self, osd: OsdKind) -> bool {
        self.springs
            .osd_value
            .set_target(osd_normalized_value(&osd));
        self.last_osd = Some(osd.clone());

        if matches!(self.mode, NotchMode::ExpandedHub) {
            return false;
        }

        self.osd_shown_at = Some(Instant::now());
        self.mode = NotchMode::TransientOsd(osd);
        self.sync_spring_targets();
        true
    }

    /// Enqueue or immediately present a desktop notification.
    pub fn push_notification(&mut self, item: NotificationItem) -> bool {
        if self.dnd && item.urgency != crate::event::NotificationUrgency::Critical {
            return false;
        }
        let dur = self.resolve_notification_timeout(&item);
        if let Some(active) = &mut self.active_notification {
            if active.id == item.id {
                *active = item;
                self.notification_shown_at = Some(Instant::now());
                self.notification_duration = dur;
                self.notification_remaining_on_pause = None;
                self.sync_spring_targets();
                return true;
            }
        }
        self.notification_queue.retain(|n| n.id != item.id);

        if self.active_notification.is_some() {
            if let Some(prev) = self.active_notification.take() {
                if self.notification_queue.len() >= 8 {
                    self.notification_queue.pop_back();
                }
                self.notification_queue.push_front(prev);
            }
        }

        self.active_notification = Some(item);
        self.notification_shown_at = Some(Instant::now());
        self.notification_duration = dur;
        self.notification_remaining_on_pause = None;

        if !matches!(self.mode, NotchMode::ExpandedHub) {
            self.mode = NotchMode::Notification;
            self.springs.height.impulse(42.0);
        }
        self.sync_spring_targets();
        true
    }

    /// Dismiss the active notification (returning its ID if any) and reveal next queued item or Idle.
    pub fn dismiss_active_notification(&mut self) -> Option<u32> {
        let dismissed = self.active_notification.take()?;
        self.notification_shown_at = None;
        self.notification_duration = None;
        self.notification_remaining_on_pause = None;

        if let Some(next) = self.notification_queue.pop_front() {
            let dur = self.resolve_notification_timeout(&next);
            self.active_notification = Some(next);
            self.notification_shown_at = Some(Instant::now());
            self.notification_duration = dur;
            if matches!(self.mode, NotchMode::Notification) {
                self.sync_spring_targets();
            }
        } else if matches!(self.mode, NotchMode::Notification) {
            self.mode = NotchMode::Idle;
            self.sync_spring_targets();
        }
        Some(dismissed.id)
    }

    pub fn close_notification_by_id(&mut self, id: u32) -> bool {
        if self
            .active_notification
            .as_ref()
            .is_some_and(|n| n.id == id)
        {
            self.dismiss_active_notification();
            return true;
        }
        let before = self.notification_queue.len();
        self.notification_queue.retain(|n| n.id != id);
        before != self.notification_queue.len()
    }

    fn resolve_notification_timeout(&self, item: &NotificationItem) -> Option<Duration> {
        match item.timeout_ms {
            Some(0) => None,
            Some(ms) => Some(Duration::from_millis(ms.clamp(1000, 30_000))),
            None => Some(Duration::from_millis(
                self.config.notifications.default_timeout_ms.max(1000),
            )),
        }
    }

    /// Remaining normalized lifetime `[0.0, 1.0]` for the notification progress hairline.
    pub fn notification_progress(&self) -> f32 {
        let Some(total) = self.notification_duration else {
            return 1.0;
        };
        let total_secs = total.as_secs_f32().max(0.001);
        if let Some(rem) = self.notification_remaining_on_pause {
            return (rem.as_secs_f32() / total_secs).clamp(0.0, 1.0);
        }
        let Some(shown) = self.notification_shown_at else {
            return 1.0;
        };
        let elapsed = shown.elapsed().as_secs_f32();
        (1.0 - elapsed / total_secs).clamp(0.0, 1.0)
    }

    /// Whether the miniature media equalizer is actively animating in the current frame.
    pub fn equalizer_is_animating(&self) -> bool {
        self.config.modules.media
            && self.config.modules.media_equalizer_animate
            && self.media.active
            && self.media.playing
            && (self.springs.compact_opacity.current > 0.05
                || (self.springs.hub_opacity.current > 0.05 && self.hub_tab == HubTab::Controls))
    }

    /// Advance springs and any active visual animations. Returns `true` if another frame is needed.
    pub fn tick_animations(&mut self, dt: f32) -> bool {
        let mut active = self.springs.advance(dt);
        if self.equalizer_is_animating() {
            self.equalizer_phase = (self.equalizer_phase + dt * 5.2) % std::f32::consts::TAU;
            active = true;
        }
        if matches!(self.mode, NotchMode::Notification)
            && self.notification_duration.is_some()
            && !self.pointer_inside
        {
            active = true;
        }
        active
    }

    /// Returns `true` ONLY while a spring or active media/notification indicator requires frames.
    /// When `false`, BarCrab stops requesting `wl_surface.frame` callbacks (0.0% idle CPU).
    pub fn needs_animation_frame(&self) -> bool {
        self.springs.is_moving()
            || self.equalizer_is_animating()
            || (matches!(self.mode, NotchMode::Notification)
                && self.notification_duration.is_some()
                && !self.pointer_inside)
    }

    /// Find the topmost interactive hit action at logical coordinates `(x, y)`.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitAction> {
        self.hit_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
            .map(|r| r.action)
    }
}

fn osd_normalized_value(osd: &OsdKind) -> f32 {
    match osd {
        OsdKind::Audio { volume, muted } => {
            if *muted {
                0.0
            } else {
                (*volume as f32 / 100.0).clamp(0.0, 1.0)
            }
        }
        OsdKind::InternalBrightness { percent } | OsdKind::ExternalBrightness { percent, .. } => {
            (*percent as f32 / 100.0).clamp(0.0, 1.0)
        }
        OsdKind::KeyboardBacklight { level, max } => {
            if *max == 0 {
                0.0
            } else {
                (*level as f32 / *max as f32).clamp(0.0, 1.0)
            }
        }
    }
}
