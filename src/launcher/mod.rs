//! Notch Spotlight / command palette state (`barcrab ctl launcher`, `Super+Space`).
//!
//! The crab opens its mouth: apps from `.desktop` files, a calculator (`=`), every
//! `barcrab ctl` command (`>`), a 2-step power menu and the clipboard ring — all in-process.

pub mod calc;
pub mod desktop;
pub mod fuzzy;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::clipboard::{ago, ClipboardRing};
use desktop::DesktopEntry;
use fuzzy::fuzzy_match;

/// Maximum result rows shown inside the mouth.
pub const MAX_ROWS: usize = 6;
/// Row pitch (logical px).
pub const ROW_H: f32 = 44.0;
/// Upper jaw (header with standing eyes) height.
pub const JAW_TOP: f32 = 60.0;
/// Lower jaw (footer hints) height.
pub const JAW_BOTTOM: f32 = 34.0;
/// Search capsule block height (incl. padding).
pub const SEARCH_BLOCK: f32 = 56.0;
/// Power confirmation window.
pub const POWER_CONFIRM: Duration = Duration::from_millis(3000);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LauncherTab {
    #[default]
    Apps,
    Clipboard,
    Commands,
    Power,
}

impl LauncherTab {
    pub const ALL: [LauncherTab; 4] = [Self::Apps, Self::Clipboard, Self::Commands, Self::Power];

    pub fn label(self) -> &'static str {
        match self {
            Self::Apps => "Uygulama",
            Self::Clipboard => "Pano",
            Self::Commands => "Komut",
            Self::Power => "Güç",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "apps" | "app" | "uygulama" => Some(Self::Apps),
            "clip" | "clipboard" | "pano" => Some(Self::Clipboard),
            "cmd" | "commands" | "komut" | "palette" => Some(Self::Commands),
            "power" | "guc" | "güç" => Some(Self::Power),
            _ => None,
        }
    }
}

/// In-process `barcrab ctl` commands reachable from the palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandId {
    Caffeine,
    Pomodoro,
    Timer5,
    TimerStop,
    Dnd,
    Dodge,
    OpenHub,
    OpenSettings,
    FollowOutput,
    Chameleon,
    ClearNotifications,
    ClearClipboard,
    Reload,
    Poke,
}

pub struct CommandSpec {
    pub id: CommandId,
    pub label: &'static str,
    pub hint: &'static str,
    pub glyph: Glyph,
}

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::Caffeine,
        label: "Kafein — uykuyu engelle",
        hint: "caffeine",
        glyph: Glyph::Cup,
    },
    CommandSpec {
        id: CommandId::Pomodoro,
        label: "Pomodoro 25 dk",
        hint: "timer 25m",
        glyph: Glyph::Timer,
    },
    CommandSpec {
        id: CommandId::Timer5,
        label: "5 dakikalık geri sayım",
        hint: "timer 5m",
        glyph: Glyph::Timer,
    },
    CommandSpec {
        id: CommandId::TimerStop,
        label: "Sayacı durdur",
        hint: "timer stop",
        glyph: Glyph::Timer,
    },
    CommandSpec {
        id: CommandId::Dnd,
        label: "Rahatsız etme",
        hint: "dnd",
        glyph: Glyph::Moon,
    },
    CommandSpec {
        id: CommandId::Dodge,
        label: "Bar'ı kaçır",
        hint: "dodge toggle",
        glyph: Glyph::Arrows,
    },
    CommandSpec {
        id: CommandId::FollowOutput,
        label: "Notch odaklı ekranı takip etsin",
        hint: "set-output follow",
        glyph: Glyph::Monitor,
    },
    CommandSpec {
        id: CommandId::Chameleon,
        label: "Bukalemun teması (duvar kağıdı rengi)",
        hint: "chameleon",
        glyph: Glyph::Palette,
    },
    CommandSpec {
        id: CommandId::OpenHub,
        label: "Hub'ı aç",
        hint: "toggle-hub",
        glyph: Glyph::Grid,
    },
    CommandSpec {
        id: CommandId::OpenSettings,
        label: "Ayarlar",
        hint: "open-settings",
        glyph: Glyph::Gear,
    },
    CommandSpec {
        id: CommandId::ClearNotifications,
        label: "Bildirim geçmişini temizle",
        hint: "clear-notifications",
        glyph: Glyph::Bell,
    },
    CommandSpec {
        id: CommandId::ClearClipboard,
        label: "Pano geçmişini temizle",
        hint: "clipboard clear",
        glyph: Glyph::Clipboard,
    },
    CommandSpec {
        id: CommandId::Reload,
        label: "Ayarları yeniden yükle",
        hint: "reload",
        glyph: Glyph::Reload,
    },
    CommandSpec {
        id: CommandId::Poke,
        label: "Yengeci dürt",
        hint: "poke",
        glyph: Glyph::Eyes,
    },
];

/// Power actions (`Reboot`, `Shutdown`, `Logout` require a second ↵ within 3 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Suspend,
    Logout,
    Reboot,
    Shutdown,
}

impl PowerAction {
    pub const ALL: [PowerAction; 5] = [
        Self::Lock,
        Self::Suspend,
        Self::Logout,
        Self::Reboot,
        Self::Shutdown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Lock => "Kilitle",
            Self::Suspend => "Askıya al",
            Self::Logout => "Oturumu kapat",
            Self::Reboot => "Yeniden başlat",
            Self::Shutdown => "Kapat",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Lock => "barcrab lock",
            Self::Suspend => "logind Suspend",
            Self::Logout => "compositor exit",
            Self::Reboot => "logind Reboot",
            Self::Shutdown => "logind PowerOff",
        }
    }

    pub fn needs_confirm(self) -> bool {
        matches!(self, Self::Logout | Self::Reboot | Self::Shutdown)
    }

    pub fn glyph(self) -> Glyph {
        match self {
            Self::Lock => Glyph::Lock,
            Self::Suspend => Glyph::Moon,
            Self::Logout => Glyph::Logout,
            Self::Reboot => Glyph::Restart,
            Self::Shutdown => Glyph::Power,
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lock" | "kilitle" => Some(Self::Lock),
            "suspend" | "sleep" => Some(Self::Suspend),
            "logout" | "exit" => Some(Self::Logout),
            "reboot" | "restart" => Some(Self::Reboot),
            "shutdown" | "poweroff" | "off" => Some(Self::Shutdown),
            _ => None,
        }
    }
}

/// Small vector glyphs drawn by the renderer (no icon fonts needed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    App,
    Calc,
    Cup,
    Timer,
    Moon,
    Arrows,
    Monitor,
    Palette,
    Grid,
    Gear,
    Bell,
    Clipboard,
    Reload,
    Eyes,
    Lock,
    Logout,
    Restart,
    Power,
    Terminal,
    Link,
    Hash,
    Text,
    Window,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LauncherAction {
    App { idx: usize, action: Option<usize> },
    CopyCalc(String),
    Command(CommandId),
    Power(PowerAction),
    Clip(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LauncherItem {
    pub title: String,
    pub subtitle: String,
    /// Highlighted char indices in `title`.
    pub highlight: Vec<usize>,
    pub glyph: Glyph,
    /// App icon name (resolved & cached by the renderer).
    pub icon_name: Option<String>,
    pub trailing: String,
    pub pinned: bool,
    pub action: LauncherAction,
}

/// Evaluated calculator state shown as the big result card.
#[derive(Debug, Clone, PartialEq)]
pub struct CalcView {
    pub expr: String,
    pub result: Result<String, String>,
}

/// What the mouth currently shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherView {
    List,
    Calc,
    Power,
}

#[derive(Debug, Default)]
pub struct LauncherState {
    pub query: String,
    pub tab: LauncherTab,
    pub items: Vec<LauncherItem>,
    pub selected: usize,
    pub scroll: usize,
    pub apps: Vec<DesktopEntry>,
    pub apps_loaded: bool,
    pub apps_loading: bool,
    pub apps_scanned_at: Option<Instant>,
    pub usage: HashMap<String, u32>,
    pub power_armed: Option<(PowerAction, Instant)>,
    pub calc: Option<CalcView>,
    pub calc_history: VecDeque<(String, String)>,
    pub status: Option<String>,
    pub opened_at: Option<Instant>,
}

fn usage_path() -> Option<PathBuf> {
    let base = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".cache"))
        })?;
    Some(base.join("barcrab").join("launcher-usage.tsv"))
}

impl LauncherState {
    pub fn new() -> Self {
        let mut s = Self::default();
        s.load_usage();
        s
    }

    fn load_usage(&mut self) {
        let Some(p) = usage_path() else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(p) else {
            return;
        };
        for line in text.lines().take(2000) {
            if let Some((id, n)) = line.split_once('\t') {
                if let Ok(n) = n.trim().parse::<u32>() {
                    self.usage.insert(id.to_string(), n);
                }
            }
        }
    }

    fn save_usage(&self) {
        let Some(p) = usage_path() else {
            return;
        };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut rows: Vec<(&String, &u32)> = self.usage.iter().collect();
        rows.sort_by(|a, b| b.1.cmp(a.1));
        let text: String = rows
            .iter()
            .take(500)
            .map(|(id, n)| format!("{id}\t{n}\n"))
            .collect();
        let _ = std::fs::write(p, text);
    }

    /// Record a successful app launch for frecency ranking.
    pub fn bump_usage(&mut self, id: &str) {
        *self.usage.entry(id.to_string()).or_insert(0) += 1;
        self.save_usage();
    }

    /// Whether the app index should be (re)scanned (first open or older than 10 minutes).
    pub fn needs_scan(&self) -> bool {
        !self.apps_loading
            && (!self.apps_loaded
                || self
                    .apps_scanned_at
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(600)))
    }

    pub fn open(&mut self, tab: LauncherTab) {
        self.query.clear();
        self.tab = tab;
        self.selected = 0;
        self.scroll = 0;
        self.power_armed = None;
        self.status = None;
        self.calc = None;
        self.opened_at = Some(Instant::now());
    }

    /// Free result rows when the mouth closes (the app index itself stays cached).
    pub fn close(&mut self) {
        self.items.clear();
        self.items.shrink_to_fit();
        self.query.clear();
        self.calc = None;
        self.power_armed = None;
        self.opened_at = None;
    }

    pub fn view(&self) -> LauncherView {
        if self.tab == LauncherTab::Power {
            return LauncherView::Power;
        }
        if self.calc.is_some() && self.items.is_empty() {
            return LauncherView::Calc;
        }
        LauncherView::List
    }

    /// Mouth content height (logical px) used for the notch geometry spring.
    pub fn content_height(&self) -> f32 {
        let body = match self.view() {
            LauncherView::Calc => {
                108.0 + 16.0 + (self.calc_history.len().min(3) as f32) * 22.0 + 24.0
            }
            LauncherView::Power => 24.0 + (PowerAction::ALL.len() as f32) * 52.0 + 8.0,
            LauncherView::List => {
                let rows = self.items.len().clamp(1, MAX_ROWS) as f32;
                rows * (ROW_H + 2.0) + 6.0
            }
        };
        let search = if self.view() == LauncherView::Power {
            0.0
        } else {
            SEARCH_BLOCK
        };
        JAW_TOP + 10.0 + search + body + 12.0 + JAW_BOTTOM
    }

    pub fn push_text(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            if self.query.chars().count() < 120 {
                self.query.push(c);
            }
        }
        self.selected = 0;
        self.scroll = 0;
        self.power_armed = None;
    }

    pub fn backspace(&mut self) -> bool {
        let popped = self.query.pop().is_some();
        if popped {
            self.selected = 0;
            self.scroll = 0;
        }
        popped
    }

    pub fn delete_word(&mut self) {
        let trimmed = self.query.trim_end().len();
        self.query.truncate(trimmed);
        let cut = self
            .query
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        self.query.truncate(cut);
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn clear_query(&mut self) {
        self.query.clear();
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn cycle_tab(&mut self, dir: i32) {
        let idx = LauncherTab::ALL
            .iter()
            .position(|t| *t == self.tab)
            .unwrap_or(0) as i32;
        let n = LauncherTab::ALL.len() as i32;
        self.tab = LauncherTab::ALL[((idx + dir).rem_euclid(n)) as usize];
        self.query.clear();
        self.selected = 0;
        self.scroll = 0;
        self.power_armed = None;
    }

    pub fn set_tab(&mut self, tab: LauncherTab) {
        if self.tab != tab {
            self.tab = tab;
            self.query.clear();
            self.selected = 0;
            self.scroll = 0;
            self.power_armed = None;
        }
    }

    pub fn row_count(&self) -> usize {
        match self.view() {
            LauncherView::Power => self.items.len(),
            _ => self.items.len(),
        }
    }

    pub fn move_selection(&mut self, delta: i32) {
        let n = self.row_count();
        if n == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(n - 1) as i32;
        self.selected = (cur + delta).rem_euclid(n as i32) as usize;
        self.power_armed = None;
        self.ensure_visible();
    }

    pub fn select(&mut self, idx: usize) {
        if idx < self.row_count() {
            self.selected = idx;
            self.ensure_visible();
        }
    }

    fn ensure_visible(&mut self) {
        let rows = if self.view() == LauncherView::Power {
            PowerAction::ALL.len()
        } else {
            MAX_ROWS
        };
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + rows {
            self.scroll = self.selected + 1 - rows;
        }
    }

    pub fn selected_action(&self) -> Option<LauncherAction> {
        if self.view() == LauncherView::Calc {
            if let Some(CalcView { result: Ok(v), .. }) = &self.calc {
                return Some(LauncherAction::CopyCalc(v.clone()));
            }
            return None;
        }
        self.items.get(self.selected).map(|i| i.action.clone())
    }

    /// The query with any mode prefix (`=` / `>`) stripped.
    fn effective_query(&self) -> &str {
        self.query.trim_start_matches(['=', '>']).trim()
    }

    /// Rebuild `items` (and the calculator card) for the current tab + query.
    pub fn refresh(&mut self, clipboard: &ClipboardRing) {
        self.items.clear();
        self.calc = None;
        let raw = self.query.trim_start();
        // Prefix shortcuts from the Apps tab
        if self.tab == LauncherTab::Apps {
            if raw.starts_with('>') {
                self.build_commands();
                self.clamp_selection();
                return;
            }
            if raw.starts_with('=') {
                let expr = raw.trim_start_matches('=').trim().to_string();
                let result = calc::evaluate(&expr).map(calc::format_number);
                self.calc = Some(CalcView { expr, result });
                self.clamp_selection();
                return;
            }
        }
        match self.tab {
            LauncherTab::Apps => self.build_apps(),
            LauncherTab::Clipboard => self.build_clipboard(clipboard),
            LauncherTab::Commands => self.build_commands(),
            LauncherTab::Power => self.build_power(),
        }
        self.clamp_selection();
    }

    fn clamp_selection(&mut self) {
        let n = self.row_count();
        if n == 0 {
            self.selected = 0;
            self.scroll = 0;
        } else {
            self.selected = self.selected.min(n - 1);
            self.ensure_visible();
        }
    }

    fn build_apps(&mut self) {
        let q = self.effective_query().to_string();
        // Inline calculator row when the query is plain math (e.g. `12*7+3`)
        if calc::looks_like_math(&q) {
            if let Ok(v) = calc::evaluate(&q) {
                let value = calc::format_number(v);
                self.items.push(LauncherItem {
                    title: format!("= {value}"),
                    subtitle: format!("{q}  ·  ↵ panoya kopyala"),
                    highlight: Vec::new(),
                    glyph: Glyph::Calc,
                    icon_name: None,
                    trailing: String::new(),
                    pinned: false,
                    action: LauncherAction::CopyCalc(value),
                });
            }
        }

        if !self.apps_loaded && self.apps.is_empty() {
            return;
        }

        let mut scored: Vec<(f32, LauncherItem)> = Vec::with_capacity(32);
        for (idx, app) in self.apps.iter().enumerate() {
            let usage = *self.usage.get(&app.id).unwrap_or(&0) as f32;
            let frecency = (1.0 + usage).ln() * 7.0;
            if q.is_empty() {
                scored.push((
                    frecency,
                    LauncherItem {
                        title: app.name.clone(),
                        subtitle: subtitle_for(app),
                        highlight: Vec::new(),
                        glyph: Glyph::App,
                        icon_name: Some(app.icon.clone()),
                        trailing: String::new(),
                        pinned: false,
                        action: LauncherAction::App { idx, action: None },
                    },
                ));
                continue;
            }
            let name_m = fuzzy_match(&q, &app.name);
            let mut best = name_m.as_ref().map(|m| m.score).unwrap_or(f32::MIN);
            for (text, w) in [
                (app.generic_name.as_str(), 0.72),
                (app.keywords.as_str(), 0.6),
                (app.exec_basename().as_str(), 0.66),
            ] {
                if text.is_empty() {
                    continue;
                }
                if let Some(m) = fuzzy_match(&q, text) {
                    best = best.max(m.score * w);
                }
            }
            if best == f32::MIN {
                continue;
            }
            let item = LauncherItem {
                title: app.name.clone(),
                subtitle: subtitle_for(app),
                highlight: name_m.map(|m| m.positions).unwrap_or_default(),
                glyph: Glyph::App,
                icon_name: Some(app.icon.clone()),
                trailing: String::new(),
                pinned: false,
                action: LauncherAction::App { idx, action: None },
            };
            scored.push((best + frecency, item));
            // Desktop actions of good matches (e.g. "Firefox: Yeni özel pencere")
            for (ai, act) in app.actions.iter().enumerate().take(3) {
                let title = format!("{}: {}", app.name, act.name);
                if let Some(m) = fuzzy_match(&q, &title) {
                    scored.push((
                        m.score * 0.82 + frecency * 0.5,
                        LauncherItem {
                            title,
                            subtitle: "Masaüstü eylemi".into(),
                            highlight: m.positions,
                            glyph: Glyph::Window,
                            icon_name: Some(app.icon.clone()),
                            trailing: String::new(),
                            pinned: false,
                            action: LauncherAction::App {
                                idx,
                                action: Some(ai),
                            },
                        },
                    ));
                }
            }
        }
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let limit = if q.is_empty() { MAX_ROWS } else { 40 };
        self.items
            .extend(scored.into_iter().take(limit).map(|(_, i)| i));
    }

    fn build_commands(&mut self) {
        let q = self.effective_query().to_string();
        let mut scored: Vec<(f32, LauncherItem)> = Vec::new();
        for (i, c) in COMMANDS.iter().enumerate() {
            let (score, hl) = if q.is_empty() {
                (-(i as f32), Vec::new())
            } else {
                let a = fuzzy_match(&q, c.label);
                let b = fuzzy_match(&q, c.hint);
                match (a, b) {
                    (Some(a), Some(b)) => {
                        if a.score >= b.score * 0.9 {
                            (a.score, a.positions)
                        } else {
                            (b.score * 0.9, Vec::new())
                        }
                    }
                    (Some(a), None) => (a.score, a.positions),
                    (None, Some(b)) => (b.score * 0.9, Vec::new()),
                    (None, None) => continue,
                }
            };
            scored.push((
                score,
                LauncherItem {
                    title: c.label.to_string(),
                    subtitle: c.hint.to_string(),
                    highlight: hl,
                    glyph: c.glyph,
                    icon_name: None,
                    trailing: String::new(),
                    pinned: false,
                    action: LauncherAction::Command(c.id),
                },
            ));
        }
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        self.items.extend(scored.into_iter().map(|(_, i)| i));
    }

    fn build_power(&mut self) {
        let q = self.effective_query().to_string();
        for p in PowerAction::ALL {
            if !q.is_empty() && fuzzy_match(&q, p.label()).is_none() {
                continue;
            }
            self.items.push(LauncherItem {
                title: p.label().to_string(),
                subtitle: p.hint().to_string(),
                highlight: Vec::new(),
                glyph: p.glyph(),
                icon_name: None,
                trailing: String::new(),
                pinned: false,
                action: LauncherAction::Power(p),
            });
        }
    }

    fn build_clipboard(&mut self, clipboard: &ClipboardRing) {
        let q = self.effective_query().to_string();
        for (idx, e) in clipboard.iter().enumerate() {
            let preview = e.preview();
            let hl = if q.is_empty() {
                Vec::new()
            } else {
                match fuzzy_match(&q, &preview) {
                    Some(m) => m.positions,
                    None => continue,
                }
            };
            let glyph = if e.looks_like_link() {
                Glyph::Link
            } else if e.looks_like_command() {
                Glyph::Terminal
            } else if e.looks_like_hash() {
                Glyph::Hash
            } else {
                Glyph::Text
            };
            self.items.push(LauncherItem {
                title: preview,
                subtitle: String::new(),
                highlight: hl,
                glyph,
                icon_name: None,
                trailing: if e.pinned { "sabit".into() } else { ago(e.at) },
                pinned: e.pinned,
                action: LauncherAction::Clip(idx),
            });
        }
    }

    /// Arm or confirm a power action. Returns `Some(action)` when it should execute now.
    pub fn press_power(&mut self, p: PowerAction) -> Option<PowerAction> {
        if !p.needs_confirm() {
            self.power_armed = None;
            return Some(p);
        }
        match self.power_armed {
            Some((armed, at)) if armed == p && at.elapsed() <= POWER_CONFIRM => {
                self.power_armed = None;
                Some(p)
            }
            _ => {
                self.power_armed = Some((p, Instant::now()));
                None
            }
        }
    }

    /// Remaining fraction (`1.0 → 0.0`) of the power confirmation window, if armed.
    pub fn power_armed_progress(&self) -> Option<(PowerAction, f32)> {
        let (p, at) = self.power_armed?;
        let total = POWER_CONFIRM.as_secs_f32();
        let left = (1.0 - at.elapsed().as_secs_f32() / total).clamp(0.0, 1.0);
        (left > 0.0).then_some((p, left))
    }

    pub fn push_calc_history(&mut self, expr: &str, value: &str) {
        if expr.trim().is_empty() {
            return;
        }
        self.calc_history.retain(|(e, _)| e.as_str() != expr.trim());
        self.calc_history
            .push_front((expr.trim().to_string(), value.to_string()));
        self.calc_history.truncate(8);
    }
}

fn subtitle_for(app: &DesktopEntry) -> String {
    if !app.generic_name.is_empty() && app.generic_name != app.name {
        app.generic_name.clone()
    } else if !app.comment.is_empty() {
        app.comment.chars().take(60).collect()
    } else {
        app.exec_basename()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn app(name: &str, generic: &str, exec: &str) -> DesktopEntry {
        DesktopEntry {
            id: format!("{}.desktop", name.to_lowercase()),
            name: name.into(),
            generic_name: generic.into(),
            comment: String::new(),
            keywords: String::new(),
            exec: exec.into(),
            icon: String::new(),
            terminal: false,
            path: Path::new("/x").to_path_buf(),
            actions: vec![desktop::DesktopAction {
                name: "Yeni özel pencere".into(),
                exec: format!("{exec} --private"),
            }],
        }
    }

    fn state() -> LauncherState {
        let mut s = LauncherState {
            apps_loaded: true,
            ..LauncherState::default()
        };
        s.apps = vec![
            app("Firefox", "Web Tarayıcı", "firefox %u"),
            app("GNOME Firmware", "Aygıt yazılımı", "gnome-firmware"),
            app("File Roller", "Arşiv yöneticisi", "file-roller"),
            app("Kitty", "Terminal", "kitty"),
        ];
        s.apps_loaded = true;
        s
    }

    #[test]
    fn app_search_ranks_firefox_first_and_offers_actions() {
        let mut s = state();
        s.open(LauncherTab::Apps);
        s.push_text("fir");
        s.refresh(&ClipboardRing::new());
        assert_eq!(s.items[0].title, "Firefox");
        assert!(s
            .items
            .iter()
            .any(|i| i.title.contains("Yeni özel pencere")));
        assert!(matches!(
            s.selected_action(),
            Some(LauncherAction::App {
                idx: 0,
                action: None
            })
        ));
    }

    #[test]
    fn prefixes_switch_to_calc_and_commands() {
        let mut s = state();
        s.open(LauncherTab::Apps);
        s.push_text("= 12 * 7 + 3");
        s.refresh(&ClipboardRing::new());
        assert_eq!(s.view(), LauncherView::Calc);
        assert_eq!(
            s.selected_action(),
            Some(LauncherAction::CopyCalc("87".into()))
        );
        s.clear_query();
        s.push_text(">kaf");
        s.refresh(&ClipboardRing::new());
        assert_eq!(
            s.items.first().map(|i| i.action.clone()),
            Some(LauncherAction::Command(CommandId::Caffeine))
        );
        s.clear_query();
        s.push_text("2+2");
        s.refresh(&ClipboardRing::new());
        assert_eq!(
            s.items.first().map(|i| i.action.clone()),
            Some(LauncherAction::CopyCalc("4".into()))
        );
    }

    #[test]
    fn power_needs_double_confirm_and_heights_are_sane() {
        let mut s = state();
        s.open(LauncherTab::Power);
        s.refresh(&ClipboardRing::new());
        assert_eq!(s.view(), LauncherView::Power);
        assert_eq!(s.press_power(PowerAction::Lock), Some(PowerAction::Lock));
        assert_eq!(s.press_power(PowerAction::Shutdown), None);
        assert!(s.power_armed_progress().is_some());
        assert_eq!(
            s.press_power(PowerAction::Shutdown),
            Some(PowerAction::Shutdown)
        );
        for tab in LauncherTab::ALL {
            s.set_tab(tab);
            s.refresh(&ClipboardRing::new());
            let h = s.content_height();
            assert!((200.0..=520.0).contains(&h), "{tab:?} height {h}");
        }
        s.move_selection(-1);
        s.move_selection(100);
    }
}
