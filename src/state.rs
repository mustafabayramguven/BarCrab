//! Notch state machine, multi-tab Expanded Hub
//! (`Controls` | `Network` | `Calendar` | `Alerts` | `Settings`),
//! spring animation bank, hit-test registry, and slider drag state.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, Timelike};

use crate::config::{
    format_hex_color, hsv_to_color, parse_hex_color, AnimationPreset, Config, DodgeMode,
    ThemeColors, ACCENT_SWATCHES, THEME_PRESETS,
};
use crate::event::{
    BatteryState, ExternalDisplayState, MediaState, NetworkState, NotificationItem,
    NotificationUrgency, OutputOption, TelemetrySnapshot, TrayItem, WorkspaceInfo,
};
use crate::ipc::protocol::DodgeAction;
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
    Calendar,
    Alerts,
    Settings,
}

/// Number of notification history cards shown per page in the `Alerts` tab.
pub const HISTORY_PAGE_SIZE: usize = 4;

/// A notification retained in the in-memory history (`Alerts` tab).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationHistoryEntry {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: NotificationUrgency,
    pub timestamp: String,
    pub unread: bool,
}

/// Interactive controls exposed by the current notch layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitAction {
    Workspace(i64),
    ToggleDnd,
    MediaPrev,
    MediaPlayPause,
    MediaNext,
    AudioMute,
    AudioMicMute,
    AudioCycleSink,
    // Network tab actions
    WifiToggle,
    BluetoothToggle,
    WifiRescan,
    WifiConnect(usize),
    // Settings tab actions (Theme, Accent color, Opacity, Animation, Monitor, Companion, Wallpaper)
    ApplyThemePreset(usize),
    SelectAccentSwatch(usize),
    SetAnimPreset(AnimationPreset),
    SelectOutput(Option<usize>),
    ToggleCompanion,
    WallpaperBrowse,
    WallpaperCycleMode,
    WallpaperCycleTransition,
    // Companion, Edge Telemetry Meters & System Tray
    PokeCompanion,
    DismissQuestion,
    TelemetryBar { is_cpu: bool },
    TrayItem(usize),
    // Calendar tab actions
    CalendarPrevMonth,
    CalendarNextMonth,
    CalendarToday,
    // Alerts (notification history) tab actions
    HistoryDismiss(usize),
    HistoryClearAll,
    // Notification
    NotificationPrimary,
    // Spotlight launcher
    LauncherTab(crate::launcher::LauncherTab),
    LauncherRow(usize),
    // Tray (DBusMenu) menu
    TrayMenuRow(usize),
    TrayMenuBack,
    // Quick tools & media
    ToggleCaffeine,
    ToggleTimer,
    OpenLauncherTab(crate::launcher::LauncherTab),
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
    MediaSeek { x: f32, w: f32 },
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
    /// Spotlight / command palette: the crab opens its mouth.
    Launcher,
    /// A tray item's DBusMenu, drawn inside the notch.
    TrayMenu,
}

/// Pomodoro / countdown timer kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerKind {
    Focus,
    Break,
    Countdown,
}

/// A running timer shown as a live pill in the compact notch.
#[derive(Debug, Clone)]
pub struct TimerState {
    pub kind: TimerKind,
    pub started: Instant,
    pub total: Duration,
}

impl TimerState {
    pub fn remaining(&self) -> Duration {
        self.total.saturating_sub(self.started.elapsed())
    }

    /// Remaining fraction `1.0 → 0.0`.
    pub fn fraction_left(&self) -> f32 {
        let total = self.total.as_secs_f32().max(0.001);
        (self.remaining().as_secs_f32() / total).clamp(0.0, 1.0)
    }

    /// `MM:SS` (or `H:MM:SS`) label.
    pub fn label(&self) -> String {
        format_duration_clock(self.remaining())
    }
}

/// `MM:SS` / `H:MM:SS` formatting for timers and caffeine.
pub fn format_duration_clock(d: Duration) -> String {
    let secs = d.as_secs() + u64::from(d.subsec_millis() > 0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Caffeine (idle inhibit) state: `until = None` means "until toggled off".
#[derive(Debug, Clone, Copy)]
pub struct CaffeineState {
    pub since: Instant,
    pub until: Option<Instant>,
}

impl CaffeineState {
    /// Minute-resolution label (`∞`, `45 dk`, `2 sa`) so the pill only redraws every 30 s.
    pub fn label(&self) -> String {
        match self.until {
            Some(t) => {
                let mins = t
                    .saturating_duration_since(Instant::now())
                    .as_secs()
                    .div_ceil(60);
                if mins >= 120 {
                    format!("{} sa", mins / 60)
                } else {
                    format!("{mins} dk")
                }
            }
            None => "∞".into(),
        }
    }
}

/// Downscaled album cover + its dominant color.
#[derive(Debug, Clone)]
pub struct AlbumArt {
    pub url: String,
    pub image: crate::event::TrayIconRgba,
    pub dominant: tiny_skia::Color,
}

/// Chameleon palette extracted from the wallpaper.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChameleonColors {
    pub accent: tiny_skia::Color,
    pub surface: tiny_skia::Color,
}

/// Extra expressive modifiers for the crab eyes derived from live state
/// (caffeine, power-menu worry, timer celebration, Spotlight focus).
#[derive(Debug, Clone, Copy)]
pub struct EyeMood {
    pub stalk_extend: f32,
    pub worried: f32,
    pub happy: f32,
    pub pupil_scale: f32,
    pub splay_deg: f32,
    pub tilt_deg: f32,
    pub look_x_override: Option<f32>,
    pub look_y_override: Option<f32>,
}

/// Horizontal dock position along the top screen edge (driven by right-click dodge or IPC).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BarHorizontalPos {
    #[default]
    Center,
    Left,
    Right,
}

impl BarHorizontalPos {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::Left => "left",
            Self::Right => "right",
        }
    }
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
    pub pos_x: Spring,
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
    pub eye_look_x: Spring,
    pub eye_look_y: Spring,
    pub eye_curious: Spring,
    pub eye_sleepy: Spring,
    pub ram_level: Spring,
    pub cpu_level: Spring,
    pub launcher_opacity: Spring,
    pub traymenu_opacity: Spring,
    pub claw_snap: Spring,
    pub claw_y: Spring,
    pub eye_happy: Spring,
    pub eye_worried: Spring,
    pub eye_alert: Spring,
    pub theme_mix: Spring,
    pub eq_bars: [Spring; 5],
    pub external_brightness: Vec<(u8, Spring)>,
}

impl NotchSprings {
    pub fn new(cfg: &Config, initial_screen_center_x: f32) -> Self {
        let params = SpringParams::from_config(&cfg.animation);
        let brisk = params.brisk();
        let crit = params.crit_damped();

        Self {
            width: Spring::new(cfg.geometry.compact_width as f32, params),
            height: Spring::new(cfg.geometry.compact_height as f32, params),
            pos_x: Spring::new(initial_screen_center_x, params),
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
            eye_look_x: Spring::normalized(0.0, brisk),
            eye_look_y: Spring::normalized(0.25, brisk),
            eye_curious: Spring::normalized(0.0, crit),
            eye_sleepy: Spring::normalized(0.0, crit),
            ram_level: Spring::normalized(0.0, crit),
            cpu_level: Spring::normalized(0.0, crit),
            launcher_opacity: Spring::normalized(0.0, crit),
            traymenu_opacity: Spring::normalized(0.0, crit),
            claw_snap: Spring::normalized(0.0, brisk),
            claw_y: Spring::new(0.0, brisk),
            eye_happy: Spring::normalized(0.0, crit),
            eye_worried: Spring::normalized(0.0, crit),
            eye_alert: Spring::normalized(0.0, crit),
            theme_mix: Spring::normalized(1.0, SpringParams::new(60.0, 15.5)),
            eq_bars: [
                Spring::normalized(0.0, brisk),
                Spring::normalized(0.0, brisk),
                Spring::normalized(0.0, brisk),
                Spring::normalized(0.0, brisk),
                Spring::normalized(0.0, brisk),
            ],
            external_brightness: Vec::new(),
        }
    }

    pub fn apply_config_params(&mut self, cfg: &Config) {
        let params = SpringParams::from_config(&cfg.animation);
        let brisk = params.brisk();
        let crit = params.crit_damped();

        self.width.set_params(params);
        self.height.set_params(params);
        self.pos_x.set_params(params);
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
        self.eye_look_x.set_params(brisk);
        self.eye_look_y.set_params(brisk);
        self.eye_curious.set_params(crit);
        self.eye_sleepy.set_params(crit);
        self.ram_level.set_params(crit);
        self.cpu_level.set_params(crit);
        self.launcher_opacity.set_params(crit);
        self.traymenu_opacity.set_params(crit);
        self.claw_snap.set_params(brisk);
        self.claw_y.set_params(brisk);
        self.eye_happy.set_params(crit);
        self.eye_worried.set_params(crit);
        self.eye_alert.set_params(crit);
        for bar in &mut self.eq_bars {
            bar.set_params(brisk);
        }
        for (_, sp) in &mut self.external_brightness {
            sp.set_params(brisk);
        }
    }

    /// Advance all springs by `dt` seconds. Returns `true` if any spring is still moving.
    pub fn advance(&mut self, dt: f32) -> bool {
        let mut moving = false;
        moving |= self.width.advance(dt);
        moving |= self.height.advance(dt);
        moving |= self.pos_x.advance(dt);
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
        moving |= self.eye_look_x.advance(dt);
        moving |= self.eye_look_y.advance(dt);
        moving |= self.eye_curious.advance(dt);
        moving |= self.eye_sleepy.advance(dt);
        moving |= self.ram_level.advance(dt);
        moving |= self.cpu_level.advance(dt);
        moving |= self.launcher_opacity.advance(dt);
        moving |= self.traymenu_opacity.advance(dt);
        moving |= self.claw_snap.advance(dt);
        moving |= self.claw_y.advance(dt);
        moving |= self.eye_happy.advance(dt);
        moving |= self.eye_worried.advance(dt);
        moving |= self.eye_alert.advance(dt);
        moving |= self.theme_mix.advance(dt);
        for bar in &mut self.eq_bars {
            moving |= bar.advance(dt);
        }
        for (_, sp) in &mut self.external_brightness {
            moving |= sp.advance(dt);
        }
        moving
    }

    pub fn is_moving(&self) -> bool {
        self.width.is_moving()
            || self.height.is_moving()
            || self.pos_x.is_moving()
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
            || self.eye_look_x.is_moving()
            || self.eye_look_y.is_moving()
            || self.eye_curious.is_moving()
            || self.eye_sleepy.is_moving()
            || self.ram_level.is_moving()
            || self.cpu_level.is_moving()
            || self.launcher_opacity.is_moving()
            || self.traymenu_opacity.is_moving()
            || self.claw_snap.is_moving()
            || self.claw_y.is_moving()
            || self.eye_happy.is_moving()
            || self.eye_worried.is_moving()
            || self.eye_alert.is_moving()
            || self.theme_mix.is_moving()
            || self.eq_bars.iter().any(Spring::is_moving)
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
    pub output_width: f32,
    pub dock_pos: BarHorizontalPos,
    pub last_dodge_side: BarHorizontalPos,
    /// When the notch last left `Center` (drives `dodge_return_secs` auto-return).
    pub dodged_since: Option<Instant>,
    /// Monitor-local cursor position reported by the compositor (Hyprland), if known.
    pub global_cursor: Option<(f32, f32)>,
    pub mode: NotchMode,
    pub hub_tab: HubTab,
    pub springs: NotchSprings,

    // Pointer & interaction state
    pub pointer_inside: bool,
    pub pointer_pos: (f32, f32),
    pub hovered_action: Option<HitAction>,
    pub drag_target: Option<DragTarget>,
    pub hit_regions: Vec<HitRegion>,
    /// Logical rects of crab appendages painted outside the shell (hanging eyes, arms)
    /// — merged into the damage and `wl_region` input masks every frame.
    pub appendage_rects: Vec<RectF>,
    /// The Slint Hub layer has running animations (keep frames coming).
    pub hub_animating: bool,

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
    pub audio_spectrum_active: bool,
    pub battery: BatteryState,
    pub network: NetworkState,
    pub telemetry: TelemetrySnapshot,
    pub tray_items: Vec<TrayItem>,
    pub available_outputs: Vec<OutputOption>,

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

    // Notification history (`Alerts` tab) — recorded even while DND is active
    pub notification_history: VecDeque<NotificationHistoryEntry>,
    pub notif_history_page: usize,

    // Calendar tab month currently displayed
    pub calendar_year: i32,
    pub calendar_month: u32,

    // Persistent Concept B shadow-cat eye companion state
    pub companion_question: Option<String>,
    pub companion_question_idx: usize,
    pub blink_phase: Option<f32>,
    pub blink_remaining: u8,
    /// Happy stalk-wiggle dance progress (`0..1`) after a celebration.
    pub wiggle_phase: Option<f32>,
    pub rng_state: u64,

    // Last OSD displayed (retained during fade-out so content doesn't vanish abruptly)
    pub last_osd: Option<OsdKind>,
    pub osd_shown_at: Option<Instant>,

    // Mini equalizer phase (fallback when real PCM monitor isn't active)
    pub equalizer_phase: f32,

    // Spotlight launcher + clipboard ring
    pub launcher: crate::launcher::LauncherState,
    pub clipboard: crate::clipboard::ClipboardRing,
    /// Open tray menu (DBusMenu), if any.
    pub tray_menu: Option<crate::traymenu::TrayMenuState>,

    // Quick tools
    pub caffeine: Option<CaffeineState>,
    pub timer: Option<TimerState>,
    pub album_art: Option<AlbumArt>,
    /// Media scrubber drag preview (`0..1`) while the seek handle is held.
    pub seek_preview: Option<f32>,

    // Chameleon theme transition (`from` → `to` over `springs.theme_mix`)
    pub chameleon: Option<ChameleonColors>,
    pub theme_from: Option<ThemeColors>,
    pub theme_to: Option<ThemeColors>,
}

impl NotchState {
    pub fn new(config: Config) -> Self {
        let colors = ThemeColors::from_config(&config);
        let (canvas_width, canvas_height) =
            config.geometry.canvas_size(config.appearance.wing_radius);
        let output_width = 1920.0_f32.max(canvas_width as f32);
        let springs = NotchSprings::new(&config, output_width * 0.5);
        let dnd = config.notifications.dnd_on_startup;
        let bg_opacity = colors.background.alpha().clamp(0.45, 1.0);
        let wallpaper_dir = config.wallpaper.directory.clone();
        let today = Local::now().date_naive();
        let seed = (Local::now().timestamp_subsec_nanos() as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64)
            ^ 0xD155_1201;

        let mut state = Self {
            config,
            colors,
            canvas_width,
            canvas_height,
            output_width,
            dock_pos: BarHorizontalPos::Center,
            last_dodge_side: BarHorizontalPos::Right,
            dodged_since: None,
            global_cursor: None,
            mode: NotchMode::Idle,
            hub_tab: HubTab::Controls,
            springs,
            pointer_inside: false,
            pointer_pos: (0.0, 0.0),
            hovered_action: None,
            drag_target: None,
            hit_regions: Vec::with_capacity(64),
            appendage_rects: Vec::with_capacity(6),
            hub_animating: false,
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
            audio_spectrum_active: false,
            battery: BatteryState::default(),
            network: NetworkState::default(),
            telemetry: TelemetrySnapshot::default(),
            tray_items: Vec::new(),
            available_outputs: Vec::new(),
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
            notification_history: VecDeque::new(),
            notif_history_page: 0,
            calendar_year: today.year(),
            calendar_month: today.month(),
            companion_question: None,
            companion_question_idx: 0,
            blink_phase: None,
            blink_remaining: 0,
            wiggle_phase: None,
            rng_state: seed.max(1),
            last_osd: None,
            osd_shown_at: None,
            equalizer_phase: 0.0,
            launcher: crate::launcher::LauncherState::new(),
            tray_menu: None,
            clipboard: crate::clipboard::ClipboardRing::new(),
            caffeine: None,
            timer: None,
            album_art: None,
            seek_preview: None,
            chameleon: None,
            theme_from: None,
            theme_to: None,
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

    /// Update active monitor logical width (1080p, 1440p, 2x HiDPI, multi-monitor)
    /// and re-clamp horizontal position smoothly (snapping if currently idle/settled).
    pub fn set_output_width(&mut self, width: u32, snap_if_settled: bool) {
        let new_w = (width as f32).max(self.canvas_width as f32);
        if (new_w - self.output_width).abs() < 0.5 {
            return;
        }
        let was_settled = !self.springs.pos_x.is_moving();
        self.output_width = new_w;
        let tx = self
            .compute_target_screen_x(self.springs.width.target, self.springs.wing_radius.target);
        if snap_if_settled && was_settled {
            self.springs.pos_x.snap(tx);
        } else {
            self.springs.pos_x.set_target(tx);
        }
    }

    /// Compute the target screen-space horizontal center X (logical px) for the current
    /// `dock_pos` and notch dimensions, guaranteed never to overflow past screen edges.
    pub fn compute_target_screen_x(&self, target_width: f32, wing_radius: f32) -> f32 {
        let edge_pad = self.config.geometry.dodge_edge_padding.min(200) as f32;
        let half_span = target_width * 0.5 + wing_radius;
        let min_x = (edge_pad + half_span).min(self.output_width * 0.5);
        let max_x = (self.output_width - edge_pad - half_span).max(min_x);
        match self.dock_pos {
            BarHorizontalPos::Center => (self.output_width * 0.5).clamp(min_x, max_x),
            BarHorizontalPos::Left => min_x,
            BarHorizontalPos::Right => max_x,
        }
    }

    /// Non-negative Wayland layer-surface left margin (`Anchor::TOP | Anchor::LEFT`)
    /// tracking `springs.pos_x` so the compact SHM surface glides cleanly across the top bezel
    /// while leaving the vacated screen area 100% outside the surface (true click-through).
    pub fn surface_left_margin(&self) -> i32 {
        let max_margin = (self.output_width - self.canvas_width as f32).max(0.0);
        (self.springs.pos_x.current - self.canvas_width as f32 * 0.5)
            .clamp(0.0, max_margin)
            .round() as i32
    }

    /// Move the bar horizontally to `pos`, adding subtle eye inertia glance toward travel direction.
    pub fn set_dock_pos(&mut self, pos: BarHorizontalPos) -> BarHorizontalPos {
        let prev_x = self.springs.pos_x.current;
        self.dock_pos = pos;
        if matches!(pos, BarHorizontalPos::Left | BarHorizontalPos::Right) {
            self.last_dodge_side = pos;
            self.dodged_since = Some(Instant::now());
        } else {
            self.dodged_since = None;
        }
        self.sync_spring_targets();
        let dx = self.springs.pos_x.target - prev_x;
        if dx.abs() > 8.0 {
            let dir = dx.signum();
            // Subtle tactile spring momentum + playful eye glance in dodge direction
            self.springs.pos_x.impulse(dir * 120.0);
            if self.config.companion.enabled {
                self.springs.eye_look_x.set_target(dir * 0.92);
                self.springs.eye_look_y.set_target(0.32);
                self.trigger_blink(false);
            }
        }
        self.dock_pos
    }

    /// How long until a dodged notch should slide back to `Center`.
    ///
    /// - `None`: nothing pending (centered, or `dodge_return_secs = 0`).
    /// - `Some(Duration::ZERO)`: return now.
    /// - `Some(d)`: check again after `d` (countdown running, or paused because the user
    ///   is interacting with the notch or the cursor sits where the notch would land).
    pub fn dodge_return_check(&self, now: Instant) -> Option<Duration> {
        let secs = self.config.geometry.dodge_return_secs;
        if secs == 0 || matches!(self.dock_pos, BarHorizontalPos::Center) {
            return None;
        }
        let since = self.dodged_since?;
        let due = since + Duration::from_secs(u64::from(secs.min(3600)));
        if now < due {
            return Some(due - now);
        }
        let retry = Duration::from_secs(1);
        if !matches!(self.mode, NotchMode::Idle)
            || self.pointer_inside
            || self.drag_target.is_some()
        {
            return Some(retry);
        }
        if let Some((cx, cy)) = self.global_cursor {
            if self.in_center_return_zone(cx, cy) {
                return Some(retry);
            }
        }
        Some(Duration::ZERO)
    }

    /// Fraction of the auto-return countdown still left (`1.0` just dodged, `0.0` due),
    /// or `None` when no return is pending. Drawn as a hairline under the dodged notch.
    pub fn dodge_return_remaining(&self, now: Instant) -> Option<f32> {
        let secs = self.config.geometry.dodge_return_secs;
        if secs == 0 || matches!(self.dock_pos, BarHorizontalPos::Center) {
            return None;
        }
        let since = self.dodged_since?;
        let total = secs.min(3600) as f32;
        let left = 1.0 - now.saturating_duration_since(since).as_secs_f32() / total;
        Some(left.clamp(0.0, 1.0))
    }

    /// The screen area the compact notch occupies when centered (plus a small margin).
    pub fn in_center_return_zone(&self, x: f32, y: f32) -> bool {
        let g = &self.config.geometry;
        let half = g.compact_width as f32 * 0.5 + self.springs.wing_radius.target.max(0.0) + 24.0;
        let center = self.output_width * 0.5;
        (x - center).abs() <= half && y <= g.compact_height as f32 + 48.0
    }

    /// Smart right-click dodge transition based on `config.geometry.dodge_mode` and pointer position.
    ///
    /// - `AwayAndCenter`: from `Center`, dodges away from the clicked half (`Left` or `Right`);
    ///   from `Left`/`Right`, returns cleanly to `Center`.
    /// - `Cycle`: cycles deterministically `Center -> Right -> Left -> Center`.
    pub fn trigger_right_click_dodge(&mut self, pointer_local_x: f32) -> BarHorizontalPos {
        let next = match self.config.geometry.dodge_mode {
            DodgeMode::AwayAndCenter => match self.dock_pos {
                BarHorizontalPos::Center => {
                    let geom = self.current_geometry();
                    if pointer_local_x < geom.center_x {
                        BarHorizontalPos::Right
                    } else {
                        BarHorizontalPos::Left
                    }
                }
                BarHorizontalPos::Left | BarHorizontalPos::Right => BarHorizontalPos::Center,
            },
            DodgeMode::Cycle => match self.dock_pos {
                BarHorizontalPos::Center => BarHorizontalPos::Right,
                BarHorizontalPos::Right => BarHorizontalPos::Left,
                BarHorizontalPos::Left => BarHorizontalPos::Center,
            },
        };
        self.set_dock_pos(next)
    }

    /// Execute an explicit IPC/CLI dodge action (`left | right | center | toggle`).
    pub fn apply_dodge_action(&mut self, action: DodgeAction) -> BarHorizontalPos {
        let next = match action {
            DodgeAction::Left => BarHorizontalPos::Left,
            DodgeAction::Right => BarHorizontalPos::Right,
            DodgeAction::Center => BarHorizontalPos::Center,
            DodgeAction::Toggle => match self.dock_pos {
                BarHorizontalPos::Center => match self.last_dodge_side {
                    BarHorizontalPos::Left => BarHorizontalPos::Right,
                    BarHorizontalPos::Right | BarHorizontalPos::Center => BarHorizontalPos::Left,
                },
                BarHorizontalPos::Left | BarHorizontalPos::Right => BarHorizontalPos::Center,
            },
        };
        self.set_dock_pos(next)
    }

    /// Effective horizontal eye look combining cursor gaze with smooth horizontal slide inertia.
    pub fn effective_eye_look_x(&self) -> f32 {
        let vel = self.springs.pos_x.velocity;
        if vel.abs() > 18.0 {
            let inertia = (vel / 1100.0).clamp(-1.0, 1.0);
            let blend = (vel.abs() / 600.0).clamp(0.0, 0.85);
            (self.springs.eye_look_x.current * (1.0 - blend) + inertia * blend).clamp(-1.0, 1.0)
        } else {
            self.springs.eye_look_x.current.clamp(-1.0, 1.0)
        }
    }

    /// Current animated notch silhouette in logical surface coordinates.
    pub fn current_geometry(&self) -> NotchGeometry {
        let max_w = (self.canvas_width as f32 - 36.0).max(96.0);
        let width = self.springs.width.current.clamp(96.0, max_w);
        let max_h = (self.canvas_height as f32 - 12.0).max(22.0);
        let height = self.springs.height.current.clamp(22.0, max_h);
        let wing_radius = self.springs.wing_radius.current;
        let surface_x = self.surface_left_margin() as f32;
        // The Hub's arms and slider pills reach past the shell: keep them on the canvas.
        let limb_room =
            crate::config::HUB_LIMB_SPAN as f32 * 0.5 * self.springs.hub_opacity.unit_clamped();
        let side = (wing_radius + 2.0).max(limb_room);
        let min_local_cx = width * 0.5 + side;
        let max_local_cx = (self.canvas_width as f32 - width * 0.5 - side).max(min_local_cx);
        let center_x = (self.springs.pos_x.current - surface_x).clamp(min_local_cx, max_local_cx);

        NotchGeometry {
            center_x,
            width,
            height,
            corner_radius: self.springs.corner_radius.current,
            wing_radius,
            scallop: 9.0 * self.springs.hub_opacity.unit_clamped(),
        }
    }

    /// Hub shell height (fixed; long pages scroll inside it).
    pub fn hub_body_height(&self) -> f32 {
        let room = (self.canvas_height as f32 - crate::config::HUB_LEG_SPAN as f32).max(200.0);
        (self.config.geometry.hub_height() as f32).min(room)
    }

    /// Hub shell width.
    pub fn hub_body_width(&self) -> f32 {
        let room = (self.canvas_width as f32 - crate::config::HUB_LIMB_SPAN as f32).max(300.0);
        (self.config.geometry.hub_width() as f32).min(room)
    }

    /// Compute dynamic compact width taking active contextual pills, cartoon eyes,
    /// far-left RAM / far-right CPU edge bars, tray icons, audio equalizer, and question pill into account.
    pub fn compute_compact_width(&self) -> f32 {
        let min_base = if self.config.companion.enabled {
            304.0
        } else {
            0.0
        };
        let base = (self.config.geometry.compact_width as f32).max(min_base);
        let mut extra = 0.0_f32;
        if self.config.modules.telemetry {
            extra += 18.0;
        }
        if self.config.modules.workspaces && self.workspaces.len() > 5 {
            extra += ((self.workspaces.len().min(9) - 5) as f32) * 14.0;
        }
        if self.show_compact_equalizer() {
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
        if self.unread_notification_count() > 0 {
            extra += 24.0;
        }
        if self.config.modules.tray && !self.tray_items.is_empty() {
            let shown = self.tray_items.len().min(3) as f32;
            extra += shown * 19.0 + 4.0;
        }
        if let Some(ref t) = self.timer {
            extra += 34.0 + (t.label().len() as f32) * 6.2;
        }
        if let Some(c) = self.caffeine {
            extra += 30.0 + (c.label().chars().count() as f32) * 6.0;
        }
        if self.config.tools.now_playing_morph
            && self.config.modules.media
            && self.media.active
            && self.media.playing
        {
            extra += 126.0 + if self.album_art.is_some() { 26.0 } else { 0.0 };
        }
        if self.config.companion.enabled {
            if let Some(ref q) = self.companion_question {
                let q_w = ((q.chars().count() as f32) * 6.4 + 26.0).clamp(110.0, 210.0);
                extra += q_w;
            }
        }
        let hover_boost = if matches!(self.mode, NotchMode::Idle) && self.pointer_inside {
            12.0
        } else {
            0.0
        };
        (base + extra + hover_boost).min(self.canvas_width as f32 - 44.0)
    }

    /// Whether the equalizer bars should be displayed in the compact idle notch.
    pub fn show_compact_equalizer(&self) -> bool {
        (self.config.modules.audio_visualizer && self.audio_spectrum_active)
            || (self.config.modules.media && self.media.active)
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
                self.hub_body_width(),
                self.hub_body_height(),
                (a.corner_radius + 10.0).min(34.0),
                a.wing_radius,
            ),
            NotchMode::Notification => {
                let extra_h = if self.config.companion.enabled {
                    20.0
                } else {
                    0.0
                };
                (
                    g.notification_width as f32,
                    g.notification_height as f32 + extra_h,
                    (a.corner_radius + 2.0).min(24.0),
                    a.wing_radius,
                )
            }
            NotchMode::TransientOsd(_) => {
                // Crab eyes hang below the OSD pill, so it needs no extra header room.
                let h = g.osd_height as f32;
                (
                    g.osd_width as f32,
                    h,
                    a.corner_radius.min(h * 0.5),
                    a.wing_radius,
                )
            }
            NotchMode::Launcher => (
                self.launcher_width(),
                self.launcher_height(),
                (a.corner_radius + 10.0).min(30.0),
                a.wing_radius,
            ),
            NotchMode::TrayMenu => {
                let (w, h) = self
                    .tray_menu
                    .as_ref()
                    .map(|m| (m.content_width(), m.content_height()))
                    .unwrap_or((crate::traymenu::MIN_WIDTH, 120.0));
                (
                    w.min(self.canvas_width as f32 - 44.0),
                    h.min(self.canvas_height as f32 - 6.0),
                    (a.corner_radius + 6.0).min(24.0),
                    a.wing_radius,
                )
            }
        };

        let tx = self.compute_target_screen_x(tw, twing);
        self.springs.width.set_target(tw);
        self.springs.height.set_target(th);
        self.springs.pos_x.set_target(tx);
        self.springs.corner_radius.set_target(tr);
        self.springs.wing_radius.set_target(twing);
        self.springs
            .hover
            .set_target(if self.pointer_inside { 1.0 } else { 0.0 });
        self.springs
            .eye_sleepy
            .set_target(if self.dnd { 1.0 } else { 0.0 });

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
        self.springs
            .launcher_opacity
            .set_target(if matches!(self.mode, NotchMode::Launcher) {
                1.0
            } else {
                0.0
            });
        self.springs
            .traymenu_opacity
            .set_target(if matches!(self.mode, NotchMode::TrayMenu) {
                1.0
            } else {
                0.0
            });
    }

    /// Theme colors with the Chameleon overrides applied on top of the config.
    pub fn chameleon_theme(&self, ch: ChameleonColors) -> ThemeColors {
        let mut t = ThemeColors::from_config(&self.config);
        let keep_a = |c: tiny_skia::Color, a: f32| {
            tiny_skia::Color::from_rgba(c.red(), c.green(), c.blue(), a).unwrap_or(c)
        };
        let lift = |c: tiny_skia::Color, d: f32| {
            tiny_skia::Color::from_rgba(
                (c.red() + d).min(1.0),
                (c.green() + d).min(1.0),
                (c.blue() + d).min(1.0),
                c.alpha(),
            )
            .unwrap_or(c)
        };
        t.background = keep_a(ch.surface, t.background.alpha());
        t.background_bottom = keep_a(lift(ch.surface, 0.025), t.background_bottom.alpha());
        t.accent = ch.accent;
        t.accent_secondary = tiny_skia::Color::from_rgba(
            ch.accent.red() * 0.78,
            ch.accent.green() * 0.78,
            ch.accent.blue() * 0.78,
            1.0,
        )
        .unwrap_or(ch.accent);
        t.urgency_normal = ch.accent;
        t
    }

    /// Smoothly blend the live theme toward the Chameleon palette.
    pub fn apply_chameleon(&mut self, ch: ChameleonColors) {
        self.chameleon = Some(ch);
        let to = self.chameleon_theme(ch);
        self.theme_from = Some(self.colors);
        self.theme_to = Some(to);
        self.springs.theme_mix.snap(0.0);
        self.springs.theme_mix.set_target(1.0);
    }

    /// Smoothly return to the configured (monochrome) theme.
    pub fn clear_chameleon(&mut self) {
        let to = ThemeColors::from_config(&self.config);
        self.theme_from = Some(self.colors);
        self.theme_to = Some(to);
        self.springs.theme_mix.snap(0.0);
        self.springs.theme_mix.set_target(1.0);
    }

    /// Spotlight mouth width (logical px).
    pub fn launcher_width(&self) -> f32 {
        let max_w = (self.canvas_width as f32 - 44.0).max(300.0);
        (self.config.geometry.launcher_width as f32).clamp(300.0, max_w)
    }

    /// Spotlight mouth height for the current results (logical px).
    pub fn launcher_height(&self) -> f32 {
        let max_h = (self.canvas_height as f32 - 14.0).max(200.0);
        self.launcher.content_height().clamp(180.0, max_h)
    }

    /// Live expressive modifiers for the crab eyes.
    pub fn eye_mood(&self) -> EyeMood {
        let alert = self.springs.eye_alert.unit_clamped();
        let worried = self.springs.eye_worried.unit_clamped();
        let happy = self.springs.eye_happy.unit_clamped();
        let wiggle = self
            .wiggle_phase
            .map(|p| (p * std::f32::consts::TAU * 3.0).sin() * 14.0 * (1.0 - p))
            .unwrap_or(0.0);
        EyeMood {
            stalk_extend: 1.0 + 0.32 * alert,
            worried,
            happy,
            pupil_scale: 1.0 - 0.38 * alert,
            splay_deg: wiggle,
            tilt_deg: 0.0,
            look_x_override: None,
            look_y_override: if alert > 0.5 { Some(0.0) } else { None },
        }
    }

    /// Switch the active Expanded Hub tab with smooth height morphing.
    pub fn set_hub_tab(&mut self, tab: HubTab) {
        if tab == HubTab::Alerts {
            self.mark_notifications_read();
        }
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
    ///
    /// Every notification is recorded into `notification_history` (even while DND is active).
    /// Returns `false` when the popup was suppressed by DND (history still updated).
    pub fn push_notification(&mut self, item: NotificationItem) -> bool {
        self.record_history(&item);
        if self.dnd && item.urgency != NotificationUrgency::Critical {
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
        if self.config.companion.enabled {
            self.springs.eye_curious.set_target(0.65);
            self.trigger_blink(false);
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
        } else {
            if self.companion_question.is_none() {
                self.springs.eye_curious.set_target(0.0);
            }
            if matches!(self.mode, NotchMode::Notification) {
                self.mode = NotchMode::Idle;
                self.sync_spring_targets();
            }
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

    /// Insert (or update in place by `id`) a notification into the bounded history.
    fn record_history(&mut self, item: &NotificationItem) {
        let viewing_alerts =
            matches!(self.mode, NotchMode::ExpandedHub) && self.hub_tab == HubTab::Alerts;
        let entry = NotificationHistoryEntry {
            id: item.id,
            app_name: item.app_name.clone(),
            summary: item.summary.clone(),
            body: item.body.clone(),
            urgency: item.urgency,
            timestamp: Local::now().format("%H:%M").to_string(),
            unread: !viewing_alerts,
        };
        if let Some(pos) = self
            .notification_history
            .iter()
            .position(|e| e.id == item.id)
        {
            self.notification_history.remove(pos);
        }
        self.notification_history.push_front(entry);
        let cap = self.config.notifications.max_history.max(1);
        self.notification_history.truncate(cap);
        self.clamp_history_page();
    }

    /// Number of history entries not yet seen in the `Alerts` tab.
    pub fn unread_notification_count(&self) -> usize {
        self.notification_history
            .iter()
            .filter(|e| e.unread)
            .count()
    }

    /// Mark all history entries as read.
    pub fn mark_notifications_read(&mut self) {
        for e in &mut self.notification_history {
            e.unread = false;
        }
    }

    /// Remove a single history entry by its global index.
    pub fn remove_history_item(&mut self, index: usize) -> bool {
        let removed = self.notification_history.remove(index).is_some();
        self.clamp_history_page();
        if removed {
            self.sync_spring_targets();
        }
        removed
    }

    /// Clear the entire notification history.
    pub fn clear_notification_history(&mut self) {
        self.notification_history.clear();
        self.notif_history_page = 0;
        self.sync_spring_targets();
    }

    /// Total number of history pages (always at least 1).
    pub fn history_page_count(&self) -> usize {
        self.notification_history
            .len()
            .div_ceil(HISTORY_PAGE_SIZE)
            .max(1)
    }

    pub fn history_prev_page(&mut self) {
        if self.notif_history_page > 0 {
            self.notif_history_page -= 1;
            self.sync_spring_targets();
        }
    }

    pub fn history_next_page(&mut self) {
        if self.notif_history_page + 1 < self.history_page_count() {
            self.notif_history_page += 1;
            self.sync_spring_targets();
        }
    }

    fn clamp_history_page(&mut self) {
        let max_page = self.history_page_count() - 1;
        self.notif_history_page = self.notif_history_page.min(max_page);
    }

    /// Navigate the calendar one month back.
    pub fn calendar_prev_month(&mut self) {
        if self.calendar_month <= 1 {
            self.calendar_month = 12;
            self.calendar_year -= 1;
        } else {
            self.calendar_month -= 1;
        }
    }

    /// Navigate the calendar one month forward.
    pub fn calendar_next_month(&mut self) {
        if self.calendar_month >= 12 {
            self.calendar_month = 1;
            self.calendar_year += 1;
        } else {
            self.calendar_month += 1;
        }
    }

    /// Jump the calendar back to the current month.
    pub fn calendar_reset_today(&mut self) {
        let today = Local::now().date_naive();
        self.calendar_year = today.year();
        self.calendar_month = today.month();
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

    /// Fast zero-dep xorshift64 PRNG for organic blink & question intervals.
    pub fn next_rand_u64(&mut self) -> u64 {
        let mut x = self.rng_state.max(1);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    /// Update telemetry snapshot and glide the far-left RAM / far-right CPU edge meter springs.
    pub fn set_telemetry(&mut self, snapshot: TelemetrySnapshot) {
        self.telemetry = snapshot;
        self.sync_telemetry_springs();
    }

    /// Sync RAM and CPU edge meter spring targets from the current `telemetry` snapshot.
    pub fn sync_telemetry_springs(&mut self) {
        let ram = (self.telemetry.ram_percent / 100.0).clamp(0.0, 1.0);
        let cpu = (self.telemetry.cpu_percent / 100.0).clamp(0.0, 1.0);
        // The RAM/CPU arms only exist in the compact bar: while it is hidden (Hub open,
        // Spotlight …) jump straight to the new level instead of animating unseen frames.
        if self.springs.compact_opacity.current < 0.02 {
            self.springs.ram_level.snap(ram);
            self.springs.cpu_level.snap(cpu);
        } else {
            self.springs.ram_level.set_target(ram);
            self.springs.cpu_level.set_target(cpu);
        }
    }

    /// Update cartoon companion eye gaze target (`norm_x` in `-1..=1`, `norm_y` in `0..=1`).
    pub fn set_eye_look(&mut self, norm_x: f32, norm_y: f32) {
        self.springs.eye_look_x.set_target(norm_x.clamp(-1.0, 1.0));
        self.springs.eye_look_y.set_target(norm_y.clamp(0.0, 1.0));
    }

    /// Start a crisp natural eyelid blink (`double = true` for a playful double-blink).
    pub fn trigger_blink(&mut self, double: bool) {
        if !self.config.companion.enabled || !self.config.companion.blink {
            return;
        }
        self.blink_phase = Some(0.0);
        self.blink_remaining = if double { 2 } else { 1 };
    }

    /// Current eyelid closure amount in `0.0` (fully open) .. `1.0` (fully shut).
    pub fn blink_amount(&self) -> f32 {
        let Some(p) = self.blink_phase else {
            return 0.0;
        };
        // Fast shut, slightly gentler open — feels lively and organic!
        let p = p.clamp(0.0, 1.0);
        if p < 0.42 {
            let t = p / 0.42;
            t * t * (3.0 - 2.0 * t)
        } else {
            let t = ((p - 0.42) / 0.58).clamp(0.0, 1.0);
            let inv = 1.0 - t;
            inv * inv * (3.0 - 2.0 * inv)
        }
    }

    /// Interactive poke on the persistent cat eyes:
    /// - In `Idle`: asks a short curious Turkish question + double-blink + head-tilt.
    /// - In `ExpandedHub` / other modes: playful double-blink + toggles curious head-tilt!
    pub fn poke_companion(&mut self) -> bool {
        if !self.config.companion.enabled {
            return false;
        }
        if matches!(self.mode, NotchMode::Idle) {
            return self.ask_companion_question(true);
        }
        let next_curious = if self.springs.eye_curious.target > 0.4 {
            0.0
        } else {
            1.0
        };
        self.springs.eye_curious.set_target(next_curious);
        self.trigger_blink(true);
        true
    }

    /// Trigger a short curious Turkish question beside the shadow-cat eyes (only when idle & not DND).
    pub fn ask_companion_question(&mut self, force: bool) -> bool {
        if !self.config.companion.enabled {
            return false;
        }
        if !force
            && (!self.config.companion.ask_questions
                || self.dnd
                || !matches!(self.mode, NotchMode::Idle))
        {
            return false;
        }
        let q = self.pick_companion_question();
        self.companion_question = Some(q);
        self.springs.eye_curious.set_target(1.0);
        self.trigger_blink(force);
        self.sync_spring_targets();
        true
    }

    /// Dismiss any active companion question and relax the curious brow expression.
    pub fn dismiss_companion_question(&mut self) -> bool {
        if self.companion_question.take().is_some() {
            self.springs.eye_curious.set_target(0.0);
            self.sync_spring_targets();
            return true;
        }
        false
    }

    fn pick_companion_question(&mut self) -> String {
        let now = Local::now();
        let hour = now.hour();
        let weekday = now.weekday();
        let roll = self.next_rand_u64();
        let pick = |pool: &[&str], r: u64| -> String {
            pool.get((r % pool.len().max(1) as u64) as usize)
                .copied()
                .unwrap_or("Sırada ne var?")
                .to_string()
        };

        // Urgent system moods first (always win)
        if self.telemetry.cpu_percent >= 85.0 {
            return pick(
                &[
                    "CPU kaynıyor, kolum yanıyor!",
                    "Fanı ben de duyuyorum",
                    "Ne derliyoruz böyle?",
                ],
                roll,
            );
        }
        if self.telemetry.ram_percent >= 85.0 {
            return pick(
                &["RAM doldu, sekme kapatalım?", "Kıskacım ağırlaştı…"],
                roll,
            );
        }
        if self.show_low_battery_pill() {
            return pick(&["Pil azaldı, şarja takalım?", "Enerjim bitiyor…"], roll);
        }

        // Contextual moods (each with a chance so the crab doesn't repeat itself)
        let mut candidates: Vec<String> = Vec::new();
        if self.caffeine.is_some() {
            candidates.push(pick(
                &["Kahve iyi geldi, uyumam!", "Gözlerim fal taşı gibi"],
                roll,
            ));
        }
        if let Some(ref t) = self.timer {
            candidates.push(match t.kind {
                TimerKind::Focus => pick(&["Odaklan, ben bekçiyim", "Sessiz, çalışıyoruz"], roll),
                TimerKind::Break => {
                    pick(&["Molada ekrana bakma!", "Biraz esne, ben beklerim"], roll)
                }
                TimerKind::Countdown => format!("{} kaldı", t.label()),
            });
        }
        if self.media.playing || self.audio_spectrum_active {
            candidates.push(pick(
                &[
                    "Bu parça iyiymiş!",
                    "Kıskaçlarım ritim tutuyor",
                    "Biraz daha açalım mı?",
                ],
                roll,
            ));
        }
        if self.battery.present && self.battery.charging && self.battery.percent < 90 {
            candidates.push("Şarj oluyoruz, oh be".into());
        }
        let unread = self.unread_notification_count();
        if unread >= 3 {
            candidates.push(format!("{unread} bildirim bekliyor"));
        }
        if self.clipboard.len() >= 20 {
            candidates.push(format!("Panoda {} şey birikti", self.clipboard.len()));
        }
        match hour {
            0..=4 => candidates.push(pick(&["Gece mesaisi mi?", "Ay doğdu, uyusak mı?"], roll)),
            6..=9 => candidates.push(pick(&["Günaydın! Kahve?", "Bugün ne inşa ediyoruz?"], roll)),
            12..=13 => candidates.push("Öğle arası mı?".into()),
            18..=21 => candidates.push(pick(&["Akşam oldu, mola?", "Günün nasıl geçti?"], roll)),
            _ => {}
        }
        match weekday {
            chrono::Weekday::Fri if hour >= 16 => candidates.push("Cuma! Hafta sonu yakın".into()),
            chrono::Weekday::Mon if hour < 12 => candidates.push("Pazartesi… dayan".into()),
            chrono::Weekday::Sat | chrono::Weekday::Sun => {
                candidates.push("Hafta sonu da mı çalışıyoruz?".into())
            }
            _ => {}
        }
        if !candidates.is_empty() && !roll.is_multiple_of(3) {
            let i = (self.next_rand_u64() % candidates.len() as u64) as usize;
            return candidates.swap_remove(i);
        }

        const POOL: &[&str] = &[
            "Bugün ne inşa ediyoruz?",
            "Bir mola zamanı mı?",
            "Su içtin mi?",
            "Kodlar yolunda mı?",
            "Yeni bir fikir mi var?",
            "Sırada ne var?",
            "Bir şeye göz mü atayım?",
            "Yan yan yürüyelim mi?",
            "Kumda biraz dinlensek?",
            "Super+Space, ağzım açık",
            "Kıskaçlarım hazır!",
            "Beni dürtmek serbest",
        ];
        let idx = self.companion_question_idx % POOL.len();
        self.companion_question_idx = self
            .companion_question_idx
            .wrapping_add(1 + (roll % 3) as usize);
        POOL[idx].to_string()
    }

    /// Apply real 5-band audio spectrum levels from the PipeWire/PulseAudio monitor.
    pub fn update_audio_spectrum(&mut self, bands: [f32; 5], active: bool) {
        let was_active = self.audio_spectrum_active;
        self.audio_spectrum_active = active;
        for (sp, &lvl) in self.springs.eq_bars.iter_mut().zip(bands.iter()) {
            sp.set_target(lvl.clamp(0.0, 1.0));
        }
        if was_active != active {
            self.sync_spring_targets();
        }
    }

    /// Resolved 5-band equalizer levels `[0.0..=1.0]` — prefers real audio spectrum when live,
    /// falling back gracefully to smooth MPRIS wave if `parec`/`pw-record` is unavailable.
    pub fn eq_bar_levels(&self) -> [f32; 5] {
        if self.config.modules.audio_visualizer
            && (self.audio_spectrum_active || self.springs.eq_bars.iter().any(|s| s.current > 0.02))
        {
            return [
                self.springs.eq_bars[0].unit_clamped(),
                self.springs.eq_bars[1].unit_clamped(),
                self.springs.eq_bars[2].unit_clamped(),
                self.springs.eq_bars[3].unit_clamped(),
                self.springs.eq_bars[4].unit_clamped(),
            ];
        }
        if self.media.playing {
            let offsets = [0.0_f32, 1.4, 2.7, 4.0, 5.1];
            let mut out = [0.0_f32; 5];
            for (i, &off) in offsets.iter().enumerate() {
                out[i] = ((self.equalizer_phase + off).sin() * 0.5 + 0.5).powf(0.85);
            }
            out
        } else {
            [0.14, 0.28, 0.42, 0.24, 0.14]
        }
    }

    /// Whether the fallback sine equalizer needs continuous animation frames.
    /// When real PCM audio spectrum is active, `eq_bars` springs handle motion reactively.
    pub fn equalizer_is_animating(&self) -> bool {
        !self.audio_spectrum_active
            && self.config.modules.media
            && self.config.modules.media_equalizer_animate
            && self.media.active
            && self.media.playing
            && (self.springs.compact_opacity.current > 0.05
                || (self.springs.hub_opacity.current > 0.05 && self.hub_tab == HubTab::Controls))
    }

    /// Advance springs and any active visual animations. Returns `true` if another frame is needed.
    pub fn tick_animations(&mut self, dt: f32) -> bool {
        let mut active = self.springs.advance(dt);
        if let (Some(from), Some(to)) = (self.theme_from, self.theme_to) {
            let t = self.springs.theme_mix.unit_clamped();
            self.colors = from.lerp(&to, t);
            if !self.springs.theme_mix.is_moving() {
                self.colors = to;
                self.theme_from = None;
            }
        }
        if let Some(p) = self.blink_phase {
            let next = p + dt / 0.165;
            if next >= 1.0 {
                if self.blink_remaining > 1 {
                    self.blink_remaining -= 1;
                    self.blink_phase = Some(0.0);
                    active = true;
                } else {
                    self.blink_remaining = 0;
                    self.blink_phase = None;
                }
            } else {
                self.blink_phase = Some(next);
                active = true;
            }
        }
        if let Some(p) = self.wiggle_phase {
            let next = p + dt / 1.1;
            if next >= 1.0 {
                self.wiggle_phase = None;
            } else {
                self.wiggle_phase = Some(next);
            }
            active = true;
        }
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

    /// Returns `true` ONLY while a spring, blink, or active indicator requires frames.
    /// When `false`, BarCrab stops requesting `wl_surface.frame` callbacks (0.0% idle CPU).
    pub fn needs_animation_frame(&self) -> bool {
        self.springs.is_moving()
            || self.blink_phase.is_some()
            || self.wiggle_phase.is_some()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn settle(state: &mut NotchState) {
        for _ in 0..360 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
    }

    #[test]
    fn dodge_away_and_center_moves_away_from_clicked_half() {
        let mut cfg = Config::default();
        cfg.geometry.dodge_mode = DodgeMode::AwayAndCenter;
        let mut st = NotchState::new(cfg);
        st.set_output_width(1920, true);
        settle(&mut st);

        assert_eq!(st.dock_pos, BarHorizontalPos::Center);
        let center_x = st.current_geometry().center_x;

        // Right-clicking left half -> dodges Right!
        assert_eq!(
            st.trigger_right_click_dodge(center_x - 40.0),
            BarHorizontalPos::Right
        );
        // Inertia glance turns right immediately while sliding
        assert!(st.effective_eye_look_x() > 0.0);
        settle(&mut st);
        assert!(st.springs.pos_x.current > 1500.0);

        // Right-clicking while Right -> returns to Center!
        assert_eq!(
            st.trigger_right_click_dodge(100.0),
            BarHorizontalPos::Center
        );
        settle(&mut st);
        assert!((st.springs.pos_x.current - 960.0).abs() < 1.0);

        // Right-clicking right half -> dodges Left!
        let center_x = st.current_geometry().center_x;
        assert_eq!(
            st.trigger_right_click_dodge(center_x + 40.0),
            BarHorizontalPos::Left
        );
        assert!(st.effective_eye_look_x() < 0.0);
        settle(&mut st);
        assert!(st.springs.pos_x.current < 400.0);
    }

    #[test]
    fn dodge_auto_return_waits_for_delay_and_free_center() {
        let mut cfg = Config::default();
        cfg.geometry.dodge_return_secs = 5;
        let mut st = NotchState::new(cfg);
        st.set_output_width(1920, true);
        assert_eq!(st.dodge_return_check(Instant::now()), None);

        st.apply_dodge_action(DodgeAction::Left);
        let t0 = st.dodged_since.expect("dodge timestamp");
        let early = st
            .dodge_return_check(t0 + Duration::from_secs(2))
            .expect("pending");
        assert_eq!(early, Duration::from_secs(3));
        let later = t0 + Duration::from_secs(6);
        assert_eq!(st.dodge_return_check(later), Some(Duration::ZERO));

        // Cursor parked where the notch would land: wait.
        st.global_cursor = Some((960.0, 10.0));
        assert_eq!(st.dodge_return_check(later), Some(Duration::from_secs(1)));
        st.global_cursor = Some((200.0, 600.0));
        assert_eq!(st.dodge_return_check(later), Some(Duration::ZERO));

        // Hovering the dodged notch itself: wait.
        st.pointer_inside = true;
        assert_eq!(st.dodge_return_check(later), Some(Duration::from_secs(1)));
        st.pointer_inside = false;

        // Disabled, or already centered: nothing pending.
        st.config.geometry.dodge_return_secs = 0;
        assert_eq!(st.dodge_return_check(later), None);
        st.config.geometry.dodge_return_secs = 5;
        st.apply_dodge_action(DodgeAction::Center);
        assert_eq!(st.dodge_return_check(later), None);
        assert!(st.dodged_since.is_none());
    }

    #[test]
    fn dodge_cycle_mode_cycles_center_right_left_center() {
        let mut cfg = Config::default();
        cfg.geometry.dodge_mode = DodgeMode::Cycle;
        let mut st = NotchState::new(cfg);
        st.set_output_width(2560, true);
        settle(&mut st);

        assert_eq!(st.trigger_right_click_dodge(0.0), BarHorizontalPos::Right);
        assert_eq!(st.trigger_right_click_dodge(0.0), BarHorizontalPos::Left);
        assert_eq!(st.trigger_right_click_dodge(0.0), BarHorizontalPos::Center);
    }

    #[test]
    fn dodge_clamps_expanded_hub_and_keeps_center_click_through() {
        let mut cfg = Config::default();
        cfg.geometry.dodge_edge_padding = 20;
        let mut st = NotchState::new(cfg);
        st.set_output_width(1920, true);
        settle(&mut st);

        // Dodge to Right and settle
        st.apply_dodge_action(DodgeAction::Right);
        settle(&mut st);

        let margin_r = st.surface_left_margin();
        let geom_r = st.current_geometry();
        let rects_r = geom_r.input_rects();

        // Top-center of 1920p screen (x = 960) MUST be outside every input rect.
        let screen_body_left = margin_r + rects_r[0].x;
        let screen_body_right = screen_body_left + rects_r[0].width;
        assert!(screen_body_left > 1400, "Center area must be click-through");
        assert!(
            screen_body_right <= 1920 - 18,
            "Must respect dodge_edge_padding on right edge"
        );

        // Opening ExpandedHub while dodged Right must stay strictly inside [0..1920]!
        st.set_mode(NotchMode::ExpandedHub);
        settle(&mut st);
        let margin_hub = st.surface_left_margin();
        let geom_hub = st.current_geometry();
        let hub_screen_right = margin_hub as f32 + geom_hub.right() + geom_hub.wing_radius;
        assert!(
            hub_screen_right <= 1920.0 - 18.0,
            "ExpandedHub right edge {hub_screen_right} overflowed screen!"
        );
        // ... and so must the right arm + brightness pill hanging off the shell.
        let limb_right = margin_hub as f32 + geom_hub.right() + 66.0;
        assert!(
            limb_right <= 1920.0,
            "Hub limbs {limb_right} run off the right edge"
        );
        assert!(geom_hub.right() + 66.0 <= st.canvas_width as f32);

        // Dodge to Left and check ExpandedHub never clips left edge
        st.apply_dodge_action(DodgeAction::Left);
        settle(&mut st);
        let margin_l = st.surface_left_margin();
        let geom_l = st.current_geometry();
        assert_eq!(margin_l, 0);
        let hub_screen_left = margin_l as f32 + geom_l.left() - geom_l.wing_radius;
        assert!(
            hub_screen_left >= 18.0,
            "ExpandedHub left edge {hub_screen_left} clipped off left edge!"
        );
        assert!(
            geom_l.left() - 66.0 >= 0.0,
            "left arm + pill must stay on the canvas"
        );
        // Center x=960 is completely outside left-docked surface (canvas_width < 600)
        assert!((margin_l as u32 + st.canvas_width) < 960);
    }
}
