//! Hosts the Slint `Hub` component on a `MinimalSoftwareWindow` (no Slint backend).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, NaiveDate};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{
    Color as SColor, ComponentHandle, Image, LogicalPosition, ModelRc, PhysicalSize, Rgba8Pixel,
    SharedPixelBuffer, SharedString, VecModel,
};
use tiny_skia::{Color, Pixmap};

use super::generated::{
    AlertItem, ChipItem, DayCell, DisplayItem, Hub, HubPage, SwatchItem, Theme, ThumbItem,
    TrayEntry, WifiItem, WsItem,
};
use crate::config::{AnimationPreset, ACCENT_SWATCHES, THEME_PRESETS};
use crate::event::TrayIconRgba;
use crate::state::{HubTab, NotchState, TimerKind};

/// What the user did in the Hub, executed by the app.
#[derive(Debug, Clone, PartialEq)]
pub enum HubCommand {
    Workspace(usize),
    OpenPage(HubTab),
    MediaPrev,
    MediaToggle,
    MediaNext,
    Seek {
        frac: f32,
        commit: bool,
    },
    ToggleWifi,
    ToggleBt,
    ToggleDnd,
    ToggleCaffeine,
    ToggleTimer,
    OpenClipboard,
    OpenPower,
    ToggleMic,
    CycleSink,
    TrayClick {
        index: usize,
        right: bool,
        x: f32,
        y: f32,
    },
    SetVolume(f32),
    ToggleMute,
    SetBrightness(f32),
    WifiRescan,
    WifiConnect(usize),
    CalPrev,
    CalNext,
    CalToday,
    AlertDismiss(usize),
    AlertsClear,
    Theme(usize),
    Swatch(usize),
    Hue(f32),
    BgOpacity(f32),
    Anim(usize),
    ToggleEyes,
    /// 0 = automatic, 1..=n = `available_outputs[i - 1]`, n + 1 = follow, n + 2 = all.
    Output(usize),
    WallSelect(usize),
    WallBrowse,
    WallModeNext,
    WallTransitionNext,
    Slideshow(usize),
    Display(usize, f32),
    Kbd(f32),
}

/// Data the Hub needs that does not live in `NotchState`.
#[derive(Debug, Clone, Default)]
pub struct HubInputs {
    /// Wallpaper thumbnails shown in Settings (path + ready image).
    pub thumbs: Vec<PathBuf>,
    pub version: &'static str,
}

/// Slideshow chip values (minutes).
pub const SLIDESHOW_STEPS: [u32; 4] = [0, 15, 30, 60];
pub const ANIM_PRESETS: [AnimationPreset; 3] = [
    AnimationPreset::Snappy,
    AnimationPreset::Smooth,
    AnimationPreset::Bouncy,
];

struct HostPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
}

impl Platform for HostPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

/// Cached copies of what was last pushed to Slint, so unchanged data never triggers a
/// relayout or repaint (idle stays at 0 % CPU).
#[derive(Default)]
struct Pushed {
    theme: Option<[u32; 8]>,
    workspaces: Option<Vec<(String, bool, bool)>>,
    tray: Option<Vec<(String, u64)>>,
    art_url: Option<String>,
    networks: Option<Vec<(String, u8, bool, bool)>>,
    calendar: Option<(i32, u32, NaiveDate)>,
    alerts: Option<Vec<(u32, String)>>,
    settings: Option<String>,
    thumbs: Option<Vec<PathBuf>>,
}

pub struct HubHost {
    window: Rc<MinimalSoftwareWindow>,
    pub ui: Hub,
    layer: Option<Pixmap>,
    size: (u32, u32),
    scale: f32,
    commands: Rc<RefCell<Vec<HubCommand>>>,
    pushed: Pushed,
    /// Ready thumbnails keyed by path.
    thumb_images: Vec<(PathBuf, Image)>,
}

fn scolor(c: Color) -> SColor {
    let c = c.to_color_u8();
    SColor::from_argb_u8(255, c.red(), c.green(), c.blue())
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    Color::from_rgba(
        a.red() + (b.red() - a.red()) * t,
        a.green() + (b.green() - a.green()) * t,
        a.blue() + (b.blue() - a.blue()) * t,
        1.0,
    )
    .unwrap_or(a)
}

fn color_key(c: Color) -> u32 {
    let c = c.to_color_u8();
    u32::from_be_bytes([c.red(), c.green(), c.blue(), c.alpha()])
}

/// Premultiplied tray/art raster → Slint image (optionally with rounded corners).
fn rgba_image(icon: &TrayIconRgba, radius_frac: f32) -> Image {
    let (w, h) = (icon.width.max(1), icon.height.max(1));
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let r = (w.min(h) as f32 * radius_frac).max(0.0);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let o = i * 4;
        let Some(src) = icon.pixels.get(o..o + 4) else {
            break;
        };
        let a = src[3];
        // un-premultiply
        let un = |c: u8| -> u8 {
            if a == 0 {
                0
            } else {
                ((u16::from(c) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8
            }
        };
        let cov = corner_coverage(i as u32 % w, i as u32 / w, w, h, r);
        *px = Rgba8Pixel {
            r: un(src[0]),
            g: un(src[1]),
            b: un(src[2]),
            a: (f32::from(a) * cov).round() as u8,
        };
    }
    Image::from_rgba8(buf)
}

/// Anti-aliased rounded-corner coverage of pixel `(x, y)` in a `w × h` image.
fn corner_coverage(x: u32, y: u32, w: u32, h: u32, r: f32) -> f32 {
    if r <= 0.5 {
        return 1.0;
    }
    let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
    let cx = x.clamp(r, (w as f32 - r).max(r));
    let cy = y.clamp(r, (h as f32 - r).max(r));
    let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
    (r - d + 0.5).clamp(0.0, 1.0)
}

/// BGRA (wallpaper engine) frame → Slint image with rounded corners (`radius` px).
pub fn bgra_image(width: u32, height: u32, bgra: &[u8], radius: f32) -> Image {
    let (w, h) = (width.max(1), height.max(1));
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    for (i, (px, src)) in buf
        .make_mut_slice()
        .iter_mut()
        .zip(bgra.as_chunks::<4>().0.iter())
        .enumerate()
    {
        let cov = corner_coverage(i as u32 % w, i as u32 / w, w, h, radius);
        *px = Rgba8Pixel {
            r: src[2],
            g: src[1],
            b: src[0],
            a: (255.0 * cov).round() as u8,
        };
    }
    Image::from_rgba8(buf)
}

fn fmt_rate(bps: f64) -> String {
    if bps >= 1_000_000.0 {
        format!("{:.1}M", bps / 1_000_000.0)
    } else if bps >= 1_000.0 {
        format!("{:.0}K", bps / 1_000.0)
    } else {
        format!("{bps:.0}B")
    }
}

fn fmt_us(us: i64) -> String {
    let s = (us.max(0) / 1_000_000) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

const MONTHS_TR: [&str; 12] = [
    "Ocak", "Şubat", "Mart", "Nisan", "Mayıs", "Haziran", "Temmuz", "Ağustos", "Eylül", "Ekim",
    "Kasım", "Aralık",
];

/// 6 × 7 Monday-first month grid: (day label, in this month, is today).
pub fn month_cells(year: i32, month: u32, today: NaiveDate) -> Vec<(u32, bool, bool)> {
    let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else {
        return Vec::new();
    };
    let lead = first.weekday().num_days_from_monday() as i64;
    let start = first - chrono::Duration::days(lead);
    (0..42)
        .map(|i| {
            let d = start + chrono::Duration::days(i);
            (d.day(), d.month() == month, d == today)
        })
        .collect()
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn page_of(tab: HubTab) -> HubPage {
    match tab {
        HubTab::Controls => HubPage::Main,
        HubTab::Network => HubPage::Network,
        HubTab::Calendar => HubPage::Calendar,
        HubTab::Alerts => HubPage::Alerts,
        HubTab::Settings => HubPage::Settings,
    }
}

fn tab_of(page: HubPage) -> HubTab {
    match page {
        HubPage::Main => HubTab::Controls,
        HubPage::Network => HubTab::Network,
        HubPage::Calendar => HubTab::Calendar,
        HubPage::Alerts => HubTab::Alerts,
        HubPage::Settings => HubTab::Settings,
    }
}

impl HubHost {
    /// Install the Slint platform and create the Hub. `None` if Slint is unavailable
    /// (the platform can only be installed once per process).
    pub fn new() -> Option<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(HostPlatform {
            window: window.clone(),
            start: Instant::now(),
        }))
        .ok()?;
        let ui = Hub::new().ok()?;
        let commands: Rc<RefCell<Vec<HubCommand>>> = Rc::default();
        Self::wire(&ui, &commands);
        let _ = ui.show();
        Some(Self {
            window,
            ui,
            layer: None,
            size: (0, 0),
            scale: 0.0,
            commands,
            pushed: Pushed::default(),
            thumb_images: Vec::new(),
        })
    }

    fn wire(ui: &Hub, q: &Rc<RefCell<Vec<HubCommand>>>) {
        macro_rules! on {
            ($setter:ident, |$($a:ident : $t:ty),*| $cmd:expr) => {{
                let q = q.clone();
                ui.$setter(move |$($a: $t),*| q.borrow_mut().push($cmd));
            }};
            ($setter:ident, $cmd:expr) => {{
                let q = q.clone();
                ui.$setter(move || q.borrow_mut().push($cmd));
            }};
        }
        on!(on_workspace, |i: i32| HubCommand::Workspace(
            i.max(0) as usize
        ));
        on!(on_open_page, |p: HubPage| HubCommand::OpenPage(tab_of(p)));
        on!(on_media_prev, HubCommand::MediaPrev);
        on!(on_media_toggle, HubCommand::MediaToggle);
        on!(on_media_next, HubCommand::MediaNext);
        on!(on_seek, |f: f32, c: bool| HubCommand::Seek {
            frac: f,
            commit: c
        });
        on!(on_toggle_wifi, HubCommand::ToggleWifi);
        on!(on_toggle_bt, HubCommand::ToggleBt);
        on!(on_toggle_dnd, HubCommand::ToggleDnd);
        on!(on_toggle_caffeine, HubCommand::ToggleCaffeine);
        on!(on_toggle_timer, HubCommand::ToggleTimer);
        on!(on_open_clipboard, HubCommand::OpenClipboard);
        on!(on_open_power, HubCommand::OpenPower);
        on!(on_toggle_mic, HubCommand::ToggleMic);
        on!(on_cycle_sink, HubCommand::CycleSink);
        on!(on_tray_click, |i: i32, r: bool, x: f32, y: f32| {
            HubCommand::TrayClick {
                index: i.max(0) as usize,
                right: r,
                x,
                y,
            }
        });
        on!(on_set_volume, |v: f32| HubCommand::SetVolume(v));
        on!(on_toggle_mute, HubCommand::ToggleMute);
        on!(on_set_brightness, |v: f32| HubCommand::SetBrightness(v));
        on!(on_wifi_rescan, HubCommand::WifiRescan);
        on!(on_wifi_connect, |i: i32| HubCommand::WifiConnect(
            i.max(0) as usize
        ));
        on!(on_cal_prev, HubCommand::CalPrev);
        on!(on_cal_next, HubCommand::CalNext);
        on!(on_cal_today, HubCommand::CalToday);
        on!(on_alert_dismiss, |i: i32| HubCommand::AlertDismiss(
            i.max(0) as usize
        ));
        on!(on_alerts_clear, HubCommand::AlertsClear);
        on!(on_theme, |i: i32| HubCommand::Theme(i.max(0) as usize));
        on!(on_swatch, |i: i32| HubCommand::Swatch(i.max(0) as usize));
        on!(on_set_hue, |v: f32| HubCommand::Hue(v));
        on!(on_set_bg_opacity, |v: f32| HubCommand::BgOpacity(v));
        on!(on_anim, |i: i32| HubCommand::Anim(i.max(0) as usize));
        on!(on_toggle_eyes, HubCommand::ToggleEyes);
        on!(on_output, |i: i32| HubCommand::Output(i.max(0) as usize));
        on!(on_wall_select, |i: i32| HubCommand::WallSelect(
            i.max(0) as usize
        ));
        on!(on_wall_browse, HubCommand::WallBrowse);
        on!(on_wall_mode_next, HubCommand::WallModeNext);
        on!(on_wall_transition_next, HubCommand::WallTransitionNext);
        on!(on_set_slideshow, |i: i32| HubCommand::Slideshow(
            i.max(0) as usize
        ));
        on!(on_display, |i: i32, v: f32| HubCommand::Display(
            i.max(0) as usize,
            v
        ));
        on!(on_set_kbd, |v: f32| HubCommand::Kbd(v));
    }

    /// Commands queued by Slint callbacks since the last call.
    pub fn take_commands(&self) -> Vec<HubCommand> {
        std::mem::take(&mut *self.commands.borrow_mut())
    }

    /// Match the Slint window to the bar canvas (logical size × scale).
    pub fn resize(&mut self, logical_w: u32, logical_h: u32, scale: f32) {
        let pw = (logical_w as f32 * scale).round().max(1.0) as u32;
        let ph = (logical_h as f32 * scale).round().max(1.0) as u32;
        if (pw, ph) == self.size && (scale - self.scale).abs() < 1e-3 {
            return;
        }
        self.size = (pw, ph);
        self.scale = scale;
        self.window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        self.window.set_size(PhysicalSize::new(pw, ph));
        self.layer = Pixmap::new(pw, ph);
        self.window.request_redraw();
    }

    /// Store a ready wallpaper thumbnail.
    pub fn put_thumb(&mut self, path: PathBuf, width: u32, height: u32, bgra: &[u8]) {
        self.thumb_images.retain(|(p, _)| *p != path);
        self.thumb_images
            .push((path, bgra_image(width, height, bgra, 14.0)));
        if self.thumb_images.len() > 12 {
            self.thumb_images.remove(0);
        }
        self.pushed.thumbs = None;
    }

    pub fn has_thumb(&self, path: &PathBuf) -> bool {
        self.thumb_images.iter().any(|(p, _)| p == path)
    }

    /// Push the current state into the component (only what changed).
    pub fn sync(
        &mut self,
        st: &NotchState,
        inputs: &HubInputs,
        body: (f32, f32, f32),
        reveal: f32,
    ) {
        let ui = &self.ui;
        ui.set_body_x(body.0);
        ui.set_body_w(body.1);
        ui.set_body_h(body.2);
        ui.set_reveal((reveal * 50.0).round() / 50.0);
        ui.set_page(page_of(st.hub_tab));

        // ---- theme ----
        let c = &st.colors;
        let bg = c.background_bottom;
        let white = Color::WHITE;
        let key = [
            color_key(bg),
            color_key(c.text_primary),
            color_key(c.text_secondary),
            color_key(c.accent),
            color_key(c.background),
            color_key(c.border),
            0,
            0,
        ];
        if self.pushed.theme != Some(key) {
            self.pushed.theme = Some(key);
            let t = ui.global::<Theme>();
            t.set_bg(scolor(bg));
            t.set_tile(scolor(mix(bg, white, 0.055)));
            t.set_tile_2(scolor(mix(bg, white, 0.08)));
            t.set_well(scolor(mix(bg, white, 0.12)));
            t.set_line(scolor(mix(bg, white, 0.09)));
            t.set_text(scolor(c.text_primary));
            t.set_dim(scolor(c.text_secondary));
            t.set_mute(scolor(mix(c.text_secondary, bg, 0.12)));
            t.set_accent(scolor(mix(c.accent, white, 0.55)));
            t.set_ink(scolor(bg));
            t.set_limb(scolor(mix(bg, white, 0.19)));
            t.set_claw(scolor(mix(c.text_primary, white, 0.3)));
        }

        // ---- header ----
        let ws: Vec<(String, bool, bool)> = st
            .workspaces
            .iter()
            .map(|w| (w.label.clone(), w.active, w.occupied))
            .collect();
        if self.pushed.workspaces.as_ref() != Some(&ws) {
            ui.set_workspaces(model(
                ws.iter()
                    .map(|(l, a, o)| WsItem {
                        label: l.into(),
                        active: *a,
                        occupied: *o,
                    })
                    .collect(),
            ));
            self.pushed.workspaces = Some(ws);
        }
        ui.set_clock(st.clock_text.as_str().into());
        ui.set_date(st.date_text.as_str().into());
        ui.set_unread(st.unread_notification_count() as i32);

        // ---- media ----
        let m = &st.media;
        let media_on = st.config.modules.media && m.active;
        ui.set_media_active(media_on);
        if media_on {
            ui.set_media_title(m.title.as_str().into());
            ui.set_media_artist(m.artist.as_str().into());
            ui.set_media_playing(m.playing);
            let progress = st.seek_preview.unwrap_or_else(|| m.progress());
            ui.set_media_progress((progress * 400.0).round() / 400.0);
            let len = m.length_us.max(0);
            let pos = (len as f64 * f64::from(progress)) as i64;
            ui.set_media_elapsed(fmt_us(pos).into());
            ui.set_media_remaining(if len > 0 {
                format!("-{}", fmt_us(len - pos)).into()
            } else {
                SharedString::new()
            });
        }
        let art_url = st
            .album_art
            .as_ref()
            .map(|a| a.url.clone())
            .unwrap_or_default();
        if self.pushed.art_url.as_ref() != Some(&art_url) {
            match &st.album_art {
                Some(a) => {
                    ui.set_art(rgba_image(&a.image, 0.2));
                    ui.set_has_art(true);
                    ui.set_glow(scolor(a.dominant));
                }
                None => {
                    ui.set_has_art(false);
                    ui.set_glow(scolor(mix(bg, white, 0.12)));
                }
            }
            self.pushed.art_url = Some(art_url);
        }

        // ---- toggles & tools ----
        ui.set_wifi_on(st.network.wifi_enabled);
        ui.set_bt_on(st.network.bluetooth_enabled);
        ui.set_dnd(st.dnd);
        ui.set_caffeine_on(st.caffeine.is_some());
        ui.set_caffeine_label(st.caffeine.map(|c| c.label()).unwrap_or_default().into());
        match &st.timer {
            Some(t) => {
                ui.set_timer_active(true);
                ui.set_timer_label(t.label().into());
                ui.set_timer_kind(
                    match t.kind {
                        TimerKind::Focus => "Odak",
                        TimerKind::Break => "Mola",
                        TimerKind::Countdown => "Sayaç",
                    }
                    .into(),
                );
                let total = t.total.as_secs_f32().max(1.0);
                ui.set_timer_progress(
                    ((t.remaining().as_secs_f32() / total) * 200.0).round() / 200.0,
                );
            }
            None => ui.set_timer_active(false),
        }
        ui.set_clip_count(st.clipboard.len() as i32);
        ui.set_mic_muted(st.audio_mic_muted);
        let sink = st
            .audio_sink_label
            .split([' ', '-', '('])
            .find(|s| !s.is_empty())
            .unwrap_or("Çıkış");
        ui.set_sink_label(sink.into());

        // ---- tray ----
        let tray_key: Vec<(String, u64)> = st
            .tray_items
            .iter()
            .take(8)
            .map(|t| {
                let mut h: u64 = 1469598103934665603;
                if let Some(ic) = &t.icon {
                    for b in ic.pixels.iter().step_by(7) {
                        h = (h ^ u64::from(*b)).wrapping_mul(1099511628211);
                    }
                }
                (t.service.clone(), h)
            })
            .collect();
        if self.pushed.tray.as_ref() != Some(&tray_key) {
            ui.set_tray(model(
                st.tray_items
                    .iter()
                    .take(8)
                    .map(|t| {
                        let letter = [&t.title, &t.id]
                            .into_iter()
                            .find_map(|s| s.chars().find(|c| c.is_alphanumeric()))
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_else(|| "•".into());
                        TrayEntry {
                            has_icon: t.icon.is_some(),
                            icon: t
                                .icon
                                .as_ref()
                                .map(|i| rgba_image(i, 0.0))
                                .unwrap_or_default(),
                            letter: letter.into(),
                        }
                    })
                    .collect(),
            ));
            self.pushed.tray = Some(tray_key);
        }

        // ---- footer telemetry ----
        let tm = &st.telemetry;
        let mut parts = vec![format!("CPU {:.0}%", tm.cpu_percent)];
        if tm.ram_total_gib > 0.0 {
            parts.push(format!(
                "RAM {:.1}/{:.0}G",
                tm.ram_used_gib, tm.ram_total_gib
            ));
        }
        if st.config.modules.network && (tm.net_rx_bps > 0.0 || tm.net_tx_bps > 0.0) {
            parts.push(format!(
                "↓{} ↑{}",
                fmt_rate(tm.net_rx_bps),
                fmt_rate(tm.net_tx_bps)
            ));
        }
        if st.battery.present {
            parts.push(format!(
                "Pil {}%{}",
                st.battery.percent,
                if st.battery.charging { "+" } else { "" }
            ));
        }
        ui.set_telemetry(parts.join("  ·  ").into());

        // ---- claws ----
        ui.set_audio_available(st.config.modules.audio && st.audio_available);
        ui.set_volume((f32::from(st.audio_volume) / 100.0).clamp(0.0, 1.0));
        ui.set_muted(st.audio_muted);
        let bright = st
            .internal_backlight
            .as_ref()
            .map(|b| b.percent)
            .or_else(|| st.external_displays.first().map(|d| d.brightness));
        ui.set_has_brightness(bright.is_some());
        ui.set_brightness(f32::from(bright.unwrap_or(0)) / 100.0);

        // ---- pages (only the visible one is kept up to date) ----
        match st.hub_tab {
            HubTab::Network => self.sync_network(st),
            HubTab::Calendar => self.sync_calendar(st),
            HubTab::Alerts => self.sync_alerts(st),
            HubTab::Settings => self.sync_settings(st, inputs),
            HubTab::Controls => {}
        }
    }

    fn sync_network(&mut self, st: &NotchState) {
        let ui = &self.ui;
        let n = &st.network;
        ui.set_nm_available(n.nmcli_available);
        ui.set_net_connected(n.connected);
        ui.set_net_name(
            if n.connected && !n.active_name.is_empty() {
                n.active_name.clone()
            } else {
                "Bağlı değil".into()
            }
            .into(),
        );
        let mut sub = Vec::new();
        if !n.device.is_empty() {
            sub.push(n.device.clone());
        }
        if !n.ip_addr.is_empty() {
            sub.push(n.ip_addr.clone());
        }
        if n.is_wifi && n.signal > 0 {
            sub.push(format!("sinyal %{}", n.signal));
        }
        ui.set_net_sub(sub.join("  ·  ").into());
        let tm = &st.telemetry;
        ui.set_net_speed(
            format!(
                "↓ {}/s   ↑ {}/s",
                fmt_rate(tm.net_rx_bps),
                fmt_rate(tm.net_tx_bps)
            )
            .into(),
        );
        let key: Vec<(String, u8, bool, bool)> = n
            .wifi_networks
            .iter()
            .map(|w| (w.ssid.clone(), w.signal / 5, w.secured, w.in_use))
            .collect();
        if self.pushed.networks.as_ref() != Some(&key) {
            ui.set_networks(model(
                n.wifi_networks
                    .iter()
                    .map(|w| WifiItem {
                        ssid: w.ssid.as_str().into(),
                        signal: i32::from(w.signal),
                        secured: w.secured,
                        in_use: w.in_use,
                    })
                    .collect(),
            ));
            self.pushed.networks = Some(key);
        }
    }

    fn sync_calendar(&mut self, st: &NotchState) {
        let today = Local::now().date_naive();
        let key = (st.calendar_year, st.calendar_month, today);
        if self.pushed.calendar == Some(key) {
            return;
        }
        let month = st.calendar_month.clamp(1, 12);
        self.ui.set_cal_title(
            format!("{} {}", MONTHS_TR[(month - 1) as usize], st.calendar_year).into(),
        );
        self.ui.set_cal_cells(model(
            month_cells(st.calendar_year, month, today)
                .into_iter()
                .map(|(d, cur, t)| DayCell {
                    label: d.to_string().into(),
                    current: cur,
                    today: t,
                })
                .collect(),
        ));
        self.pushed.calendar = Some(key);
    }

    fn sync_alerts(&mut self, st: &NotchState) {
        let key: Vec<(u32, String)> = st
            .notification_history
            .iter()
            .map(|h| (h.id, h.timestamp.clone()))
            .collect();
        if self.pushed.alerts.as_ref() == Some(&key) {
            return;
        }
        self.ui.set_alerts(model(
            st.notification_history
                .iter()
                .map(|h| AlertItem {
                    app: h.app_name.as_str().into(),
                    summary: h.summary.as_str().into(),
                    body: h.body.replace('\n', " ").into(),
                    time: h.timestamp.as_str().into(),
                })
                .collect(),
        ));
        self.pushed.alerts = Some(key);
    }

    fn sync_settings(&mut self, st: &NotchState, inputs: &HubInputs) {
        let ui = &self.ui;
        let cfg = &st.config;
        ui.set_hue(st.accent_hue);
        ui.set_bg_opacity(((st.bg_opacity - 0.45) / 0.55).clamp(0.0, 1.0));
        ui.set_eyes_on(cfg.companion.enabled);
        ui.set_has_kbd(st.kbd_backlight.is_some());
        ui.set_kbd(st.kbd_backlight.map(|k| k.normalized()).unwrap_or(0.0));
        ui.set_version(inputs.version.into());
        ui.set_wall_status(st.wallpaper_status.as_str().into());
        ui.set_wall_mode(
            crate::wallengine::Placement::parse(&cfg.wallpaper.mode)
                .label_tr()
                .into(),
        );
        ui.set_wall_transition(
            crate::wallengine::TransitionKind::parse(&cfg.wallpaper.transition)
                .label_tr()
                .into(),
        );

        let accent = cfg.appearance.accent.to_ascii_lowercase();
        let bgk = cfg.appearance.background.to_ascii_lowercase();
        let output = cfg.geometry.output.trim().to_string();
        let key = format!(
            "{accent}|{bgk}|{:?}|{output}|{}|{}|{}",
            cfg.animation.preset,
            cfg.wallpaper.slideshow_minutes,
            st.available_outputs
                .iter()
                .map(|o| o.name.as_str())
                .collect::<Vec<_>>()
                .join(","),
            st.external_displays
                .iter()
                .map(|d| format!("{}:{}", d.name, d.brightness))
                .collect::<Vec<_>>()
                .join(",")
        );
        if self.pushed.settings.as_ref() != Some(&key) {
            ui.set_themes(model(
                THEME_PRESETS
                    .iter()
                    .map(|p| ChipItem {
                        label: p.name.into(),
                        active: p
                            .background
                            .eq_ignore_ascii_case(&cfg.appearance.background)
                            && p.accent.eq_ignore_ascii_case(&cfg.appearance.accent),
                    })
                    .collect(),
            ));
            ui.set_swatches(model(
                ACCENT_SWATCHES
                    .iter()
                    .map(|(_, hex)| SwatchItem {
                        color: crate::config::parse_hex_color(hex)
                            .map(scolor)
                            .unwrap_or_default(),
                        active: hex.eq_ignore_ascii_case(&cfg.appearance.accent),
                    })
                    .collect(),
            ));
            ui.set_anims(model(
                ANIM_PRESETS
                    .iter()
                    .zip(["Çevik", "Yumuşak", "Yaylı"])
                    .map(|(p, l)| ChipItem {
                        label: l.into(),
                        active: *p == cfg.animation.preset,
                    })
                    .collect(),
            ));
            let mut outs = vec![ChipItem {
                label: "Otomatik".into(),
                active: output.is_empty() || output == "auto",
            }];
            outs.extend(st.available_outputs.iter().map(|o| ChipItem {
                label: o.name.as_str().into(),
                active: output == o.name,
            }));
            outs.push(ChipItem {
                label: "Odağı takip et".into(),
                active: output == "follow",
            });
            outs.push(ChipItem {
                label: "Hepsi".into(),
                active: output == "all",
            });
            ui.set_outputs(model(outs));
            ui.set_slideshow(model(
                SLIDESHOW_STEPS
                    .iter()
                    .map(|m| ChipItem {
                        label: match m {
                            0 => "Kapalı".into(),
                            60 => "1 sa".into(),
                            m => format!("{m} dk").into(),
                        },
                        active: *m == cfg.wallpaper.slideshow_minutes,
                    })
                    .collect(),
            ));
            ui.set_displays(model(
                st.external_displays
                    .iter()
                    .map(|d| DisplayItem {
                        name: d.name.as_str().into(),
                        value: f32::from(d.brightness) / 100.0,
                    })
                    .collect(),
            ));
            self.pushed.settings = Some(key);
        }

        let current = crate::wallpaper::expand_tilde(&cfg.wallpaper.current);
        let mut tkey = inputs.thumbs.clone();
        tkey.push(current.clone());
        tkey.extend(self.thumb_images.iter().map(|(p, _)| p.clone()));
        if self.pushed.thumbs.as_ref() != Some(&tkey) {
            ui.set_thumbs(model(
                inputs
                    .thumbs
                    .iter()
                    .map(|p| ThumbItem {
                        img: self
                            .thumb_images
                            .iter()
                            .find(|(tp, _)| tp == p)
                            .map(|(_, i)| i.clone())
                            .unwrap_or_default(),
                        active: *p == current,
                    })
                    .collect(),
            ));
            self.pushed.thumbs = Some(tkey);
        }
    }

    /// Run Slint timers/animations and repaint the layer if anything changed.
    /// Returns `true` when the layer was redrawn.
    pub fn render(&mut self) -> bool {
        slint::platform::update_timers_and_animations();
        let Some(layer) = self.layer.as_mut() else {
            return false;
        };
        let stride = layer.width() as usize;
        let buf: &mut [PremultipliedRgbaColor] = bytemuck::cast_slice_mut(layer.data_mut());
        self.window.draw_if_needed(|renderer| {
            renderer.render(buf, stride);
        })
    }

    /// Slint wants more frames (hover fades, slider animations).
    pub fn animating(&self) -> bool {
        self.window.window().has_active_animations()
    }

    pub fn layer(&self) -> Option<&Pixmap> {
        self.layer.as_ref()
    }

    pub fn pointer_moved(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    }

    pub fn pointer_button(&self, x: f32, y: f32, right: bool, pressed: bool) {
        let position = LogicalPosition::new(x, y);
        let button = if right {
            PointerEventButton::Right
        } else {
            PointerEventButton::Left
        };
        self.window.dispatch_event(if pressed {
            WindowEvent::PointerPressed { position, button }
        } else {
            WindowEvent::PointerReleased { position, button }
        });
    }

    pub fn pointer_scroll(&self, x: f32, y: f32, delta_y: f32) {
        self.window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(x, y),
            delta_x: 0.0,
            delta_y,
        });
    }

    pub fn pointer_left(&self) {
        self.window.dispatch_event(WindowEvent::PointerExited);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_grid_starts_on_monday_and_marks_today() {
        // December 2026 starts on a Tuesday.
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).expect("date");
        let cells = month_cells(2026, 12, today);
        assert_eq!(cells.len(), 42);
        assert_eq!(cells[0], (30, false, false), "Monday 30 Nov leads");
        assert_eq!(cells[1], (1, true, true));
        assert!(cells.iter().filter(|c| c.2).count() == 1);
        assert!(month_cells(2026, 13, today).is_empty());
    }

    #[test]
    fn rgba_image_rounds_corners() {
        let icon = TrayIconRgba {
            width: 10,
            height: 10,
            pixels: vec![255; 400],
        };
        let img = rgba_image(&icon, 0.4);
        assert_eq!(img.size().width, 10);
    }
}
