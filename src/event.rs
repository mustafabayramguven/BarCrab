//! Unified event types dispatched into BarCrab's single-threaded `calloop` event loop.

use std::path::PathBuf;

use crate::config::Config;

/// Workspace entry reported by the active compositor backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    /// Compositor-internal workspace identifier (used when focusing).
    pub id: i64,
    /// Display label (e.g., `"1"`, `"2"`, `"web"`).
    pub label: String,
    /// Output connector name (e.g., `"eDP-1"`, `"DP-1"`), if known.
    pub output: Option<String>,
    /// Whether this workspace is currently focused.
    pub active: bool,
    /// Whether the workspace contains at least one window.
    pub occupied: bool,
    /// Optional urgent flag.
    pub urgent: bool,
}

/// Snapshot of active media player state from MPRIS2.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaState {
    pub active: bool,
    pub bus_name: String,
    pub player_name: String,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    /// Current playback position in microseconds.
    pub position_us: i64,
    /// Total track length in microseconds (0 if unknown / live stream).
    pub length_us: i64,
    /// `mpris:artUrl` (`file://…` or `http(s)://…`), empty if none.
    pub art_url: String,
    /// `mpris:trackid` object path (needed for `SetPosition`).
    pub track_id: String,
}

impl MediaState {
    pub fn progress(&self) -> f32 {
        if self.length_us <= 0 {
            0.0
        } else {
            (self.position_us as f32 / self.length_us as f32).clamp(0.0, 1.0)
        }
    }
}

/// Notification urgency level per `org.freedesktop.Notifications` spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotificationUrgency {
    Low = 0,
    #[default]
    Normal = 1,
    Critical = 2,
}

impl NotificationUrgency {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Low,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }
}

/// Active desktop notification payload received via D-Bus.
#[derive(Debug, Clone)]
pub struct NotificationItem {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: NotificationUrgency,
    /// Requested expiration timeout in milliseconds (`None` = use config default, `Some(0)` = never expire).
    pub timeout_ms: Option<u64>,
    /// Whether the notification advertised a `"default"` click action.
    pub has_default_action: bool,
}

/// Discovered external DDC/CI display tracked by the async `ddcutil` worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalDisplayState {
    pub bus: u8,
    pub name: String,
    pub brightness: u8,
}

/// Snapshot of system battery status (read lazily / via UPower D-Bus signals).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatteryState {
    pub present: bool,
    pub percent: u8,
    pub charging: bool,
}

/// Lightweight CPU, RAM & network speed telemetry sampled ONLY while ExpandedHub is open.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TelemetrySnapshot {
    pub cpu_percent: f32,
    pub ram_used_gib: f32,
    pub ram_total_gib: f32,
    pub ram_percent: f32,
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
}

/// Visible Wi-Fi access point entry reported by `nmcli`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    pub ssid: String,
    pub signal: u8,
    pub secured: bool,
    pub in_use: bool,
}

/// On-demand network and Bluetooth connectivity snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkState {
    pub nmcli_available: bool,
    pub wifi_enabled: bool,
    pub bluetooth_enabled: bool,
    pub connected: bool,
    pub is_wifi: bool,
    pub active_name: String,
    pub device: String,
    pub ip_addr: String,
    pub signal: u8,
    pub wifi_networks: Vec<WifiNetwork>,
}

/// Compact premultiplied RGBA icon raster stored for a system tray app (`<= 24x24`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayIconRgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Active `org.kde.StatusNotifierItem` entry tracked by BarCrab's native D-Bus tray host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayItem {
    /// Unique watcher registration key (`"<bus><path>"`).
    pub service: String,
    pub bus_name: String,
    pub object_path: String,
    pub id: String,
    pub title: String,
    pub tooltip: String,
    pub status: String,
    pub item_is_menu: bool,
    /// DBusMenu object path (`Menu` property), empty when the item exports none.
    pub menu_path: String,
    pub icon: Option<TrayIconRgba>,
}

impl TrayItem {
    pub fn display_label(&self) -> &str {
        if !self.tooltip.is_empty() {
            &self.tooltip
        } else if !self.title.is_empty() {
            &self.title
        } else if !self.id.is_empty() {
            &self.id
        } else {
            "Tray"
        }
    }
}

/// Available Wayland monitor output selectable at runtime in Settings or via `barcrab ctl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputOption {
    pub name: String,
    pub description: String,
    pub width: i32,
    pub height: i32,
}

/// Events routed to the `calloop` main loop from background workers and IPC.
#[derive(Debug)]
pub enum AppEvent {
    /// Live hot-reloaded configuration from `~/.config/barcrab/config.toml`.
    ConfigReloaded(Box<Config>),

    /// Compositor workspace list updated.
    WorkspacesUpdated(Vec<WorkspaceInfo>),
    /// Active focused window title changed.
    ActiveWindowChanged(String),
    /// Currently focused output/monitor connector name changed (e.g., `"eDP-1"`, `"DP-1"`).
    FocusedOutputChanged(String),
    /// Global cursor position normalized relative to the active monitor's top-center notch
    /// (`norm_x` in `-1.0..=1.0`, `norm_y` in `0.0..=1.0`).
    /// Global cursor position from the compositor (Hyprland): normalized gaze values plus
    /// monitor-local logical coordinates (used by dodge auto-return).
    CursorMoved {
        norm_x: f32,
        norm_y: f32,
        local_x: f32,
        local_y: f32,
    },

    /// Audio sink & microphone state updated via `pactl subscribe`.
    AudioChanged {
        volume: u8,
        muted: bool,
        mic_muted: bool,
        sink_label: String,
        available: bool,
        show_osd: bool,
    },
    /// Real-time 5-band audio spectrum sampled from the default PipeWire/PulseAudio monitor.
    AudioSpectrum { bands: [f32; 5], active: bool },

    /// MPRIS2 player metadata or playback state updated.
    MediaChanged(MediaState),

    /// Incoming D-Bus desktop notification.
    NotificationReceived(NotificationItem),
    /// D-Bus `CloseNotification(id)` invoked by sender.
    NotificationClosedByClient(u32),

    /// Native `StatusNotifierWatcher` / SNI system tray list updated.
    TrayUpdated(Vec<TrayItem>),
    /// A tray item's DBusMenu layout arrived (initial open or after `AboutToShow`).
    TrayMenuLoaded {
        service: String,
        root: crate::dbus::menu::MenuNode,
    },
    /// The item has no usable DBusMenu: fall back to `ContextMenu`.
    TrayMenuFailed { service: String },

    /// Internal laptop backlight discovered or updated via sysfs `inotify`.
    InternalBrightnessChanged {
        device: String,
        percent: u8,
        raw: u32,
        max: u32,
        show_osd: bool,
    },

    /// External DDC/CI monitors discovered asynchronously by `ddcutil` worker.
    ExternalDisplaysDiscovered(Vec<ExternalDisplayState>),

    /// Keyboard backlight discovered or updated via UPower D-Bus or sysfs `inotify`.
    KbdBacklightChanged {
        level: u32,
        max: u32,
        show_osd: bool,
    },

    /// Battery status updated via UPower D-Bus / startup sysfs scan.
    BatteryChanged(BatteryState),

    /// On-demand Network & Bluetooth status updated.
    NetworkUpdated(NetworkState),

    /// Wallpaper folder scan finished.
    WallpapersLoaded {
        directory: String,
        files: Vec<PathBuf>,
    },

    /// Wallpaper applied via swww/awww/hyprpaper/swaybg/custom command.
    WallpaperApplied { path: String, status: String },
    /// A small wallpaper thumbnail for the Settings page (BGRA).
    WallpaperThumb {
        path: std::path::PathBuf,
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
    /// The file picker returned an image (routed to the built-in or external engine).
    WallpaperPicked { path: String },
    /// Built-in engine: a monitor-sized frame finished decoding.
    WallpaperFrame {
        output: String,
        path: String,
        generation: u64,
        frame: Result<Box<crate::wallengine::decode::Frame>, String>,
    },

    /// Spotlight `.desktop` application index scanned on a worker thread.
    AppsScanned(Vec<crate::launcher::desktop::DesktopEntry>),
    /// Album art fetched + decoded + downscaled on a worker thread.
    AlbumArtLoaded {
        url: String,
        image: Option<TrayIconRgba>,
        dominant: Option<[u8; 3]>,
    },
    /// Chameleon palette extracted from the wallpaper (`accent`, `surface`) as RGB.
    ChameleonPalette {
        path: String,
        accent: [u8; 3],
        surface: [u8; 3],
        swatches: Vec<[u8; 3]>,
    },
    /// New text selection read from the Wayland clipboard (data-control).
    ClipboardText(String),
}
