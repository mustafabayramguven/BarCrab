//! Spotlight renderer: the crab opens its mouth.
//!
//! Layout inside the morphing notch silhouette:
//! - Upper jaw (`JAW_TOP`): tab chips, clock and the *standing* crab eyes
//! - Mouth cavity: search capsule + results (or calculator card / power menu)
//! - Two pincers grip the selected row and glide between rows with a spring
//! - Lower jaw (`JAW_BOTTOM`): keyboard hints

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tiny_skia::{
    Color, LineCap, LineJoin, Mask, Paint, PathBuilder, PixmapMut, Stroke, StrokeDash, Transform,
};

use crate::config::with_alpha;
use crate::event::TrayIconRgba;
use crate::launcher::{
    Glyph, LauncherTab, LauncherView, JAW_BOTTOM, JAW_TOP, MAX_ROWS, ROW_H, SEARCH_BLOCK,
};
use crate::render::crab::draw_pincer;
use crate::render::notch::NotchGeometry;
use crate::render::text::TextStyle;
use crate::render::widgets::{
    draw_icon_lock, draw_icon_monitor, draw_icon_moon, draw_tray_icon_rgba, fill_circle,
    fill_rounded_rect, stroke_rounded_rect,
};
use crate::render::{EyeAnchor, Renderer};
use crate::state::{HitAction, HitRegion, NotchState, RectF};

/// Max decoded app icons kept in RAM (each ≤ 64×64 RGBA ≈ 16 KB).
const ICON_CACHE_CAP: usize = 64;

/// Lazily-resolved freedesktop app icons (PNG only; SVG-only themes fall back to letter tiles).
#[derive(Default)]
pub struct AppIconCache {
    map: HashMap<String, Option<TrayIconRgba>>,
    theme: Option<String>,
}

impl AppIconCache {
    pub fn get(&mut self, name: &str) -> Option<&TrayIconRgba> {
        if name.is_empty() {
            return None;
        }
        if !self.map.contains_key(name) {
            if self.map.len() >= ICON_CACHE_CAP {
                self.map.clear();
            }
            if self.theme.is_none() {
                self.theme = Some(read_gtk_icon_theme().unwrap_or_default());
            }
            let theme = self.theme.clone().unwrap_or_default();
            let icon = find_app_icon(name, &theme).and_then(|p| decode_icon(&p, 64));
            self.map.insert(name.to_string(), icon);
        }
        self.map.get(name).and_then(|o| o.as_ref())
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
    }
}

fn read_gtk_icon_theme() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let cfg = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&home).join(".config"));
    for f in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
        if let Ok(text) = std::fs::read_to_string(cfg.join(f)) {
            for line in text.lines() {
                if let Some(v) = line.trim().strip_prefix("gtk-icon-theme-name") {
                    let v = v.trim_start_matches([' ', '=']).trim().trim_matches('"');
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
        }
    }
    None
}

fn icon_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        roots.push(PathBuf::from(&home).join(".local/share/icons"));
        roots.push(PathBuf::from(&home).join(".icons"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':').filter(|d| !d.is_empty()) {
        roots.push(PathBuf::from(d).join("icons"));
    }
    roots
}

/// Resolve an app icon name to a PNG path (absolute paths are used as-is).
pub fn find_app_icon(name: &str, theme: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        return (p.is_file() && name.ends_with(".png")).then(|| p.to_path_buf());
    }
    let file = format!("{name}.png");
    let mut themes: Vec<&str> = Vec::new();
    if !theme.is_empty() {
        themes.push(theme);
    }
    themes.extend(["hicolor", "Papirus-Dark", "Papirus", "breeze", "Adwaita"]);
    let sizes = [
        "48x48", "64x64", "32x32", "96x96", "128x128", "256x256", "512x512",
    ];
    for root in icon_roots() {
        for t in &themes {
            let tdir = root.join(t);
            if !tdir.is_dir() {
                continue;
            }
            for sz in sizes {
                for sub in ["apps", "applications"] {
                    let cand = tdir.join(sz).join(sub).join(&file);
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
    }
    for pix in ["/usr/share/pixmaps", "/usr/local/share/pixmaps"] {
        let cand = Path::new(pix).join(&file);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn decode_icon(path: &Path, max_dim: u32) -> Option<TrayIconRgba> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 4 * 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let pm = tiny_skia::Pixmap::decode_png(&bytes).ok()?;
    Some(crate::dbus::tray::downscale_premul_rgba(
        pm.width(),
        pm.height(),
        pm.data().to_vec(),
        max_dim,
    ))
}

pub(super) fn stroke_pts(
    pm: &mut PixmapMut<'_>,
    pts: &[(f32, f32)],
    close: bool,
    color: Color,
    width: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let Some((&first, rest)) = pts.split_first() else {
        return;
    };
    let mut pb = PathBuilder::new();
    pb.move_to(first.0, first.1);
    for &(x, y) in rest {
        pb.line_to(x, y);
    }
    if close {
        pb.close();
    }
    if let Some(path) = pb.finish() {
        let mut p = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        p.set_color(color);
        let s = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &p, &s, Transform::from_scale(scale, scale), clip);
    }
}

fn arc_pts(cx: f32, cy: f32, r: f32, a0: f32, a1: f32, n: usize) -> Vec<(f32, f32)> {
    (0..=n)
        .map(|i| {
            let a = (a0 + (a1 - a0) * i as f32 / n as f32).to_radians();
            (cx + r * a.cos(), cy + r * a.sin())
        })
        .collect()
}

/// Draw one of the launcher's small stroke glyphs centered at `(cx, cy)` in a `size` box.
#[allow(clippy::too_many_arguments)]
pub fn draw_glyph(
    pm: &mut PixmapMut<'_>,
    glyph: Glyph,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let k = size / 16.0;
    let p = |x: f32, y: f32| (cx + (x - 8.0) * k, cy + (y - 8.0) * k);
    let w = 1.35 * k.max(0.8);
    match glyph {
        Glyph::Moon => draw_icon_moon(pm, cx, cy, size * 0.8, color, scale, clip),
        Glyph::Lock => draw_icon_lock(pm, cx, cy, size * 0.85, color, scale, clip),
        Glyph::Monitor => draw_icon_monitor(pm, cx, cy, size * 0.85, color, scale, clip),
        Glyph::Cup => {
            stroke_pts(
                pm,
                &[
                    p(3.0, 6.0),
                    p(11.0, 6.0),
                    p(11.0, 10.0),
                    p(9.5, 12.8),
                    p(4.5, 12.8),
                    p(3.0, 10.0),
                ],
                true,
                color,
                w,
                scale,
                clip,
            );
            let mut handle = arc_pts(cx + 3.6 * k, cy + 1.0 * k, 1.6 * k, -90.0, 90.0, 8);
            handle.insert(0, p(11.0, 7.4));
            stroke_pts(pm, &handle, false, color, w, scale, clip);
            stroke_pts(
                pm,
                &[p(6.0, 2.6), p(6.0, 4.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(8.5, 2.6), p(8.5, 4.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Timer => {
            let c = p(8.0, 9.0);
            stroke_pts(
                pm,
                &arc_pts(c.0, c.1, 5.0 * k, 0.0, 360.0, 28),
                true,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(pm, &[c, p(8.0, 6.4)], false, color, w, scale, clip);
            stroke_pts(
                pm,
                &[p(6.5, 2.0), p(9.5, 2.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Arrows => {
            stroke_pts(
                pm,
                &[p(2.0, 8.0), p(14.0, 8.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(5.0, 5.0), p(2.0, 8.0), p(5.0, 11.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(11.0, 5.0), p(14.0, 8.0), p(11.0, 11.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Palette => {
            let c = p(8.0, 8.0);
            stroke_pts(
                pm,
                &arc_pts(c.0, c.1, 6.0 * k, 20.0, 340.0, 28),
                false,
                color,
                w,
                scale,
                clip,
            );
            for (x, y) in [(5.5, 6.0), (8.5, 4.6), (11.0, 6.6), (6.0, 10.0)] {
                let q = p(x, y);
                fill_circle(pm, q.0, q.1, 0.95 * k, color, scale, clip);
            }
        }
        Glyph::Grid => {
            for (x, y) in [(3.0, 3.0), (9.0, 3.0), (3.0, 9.0), (9.0, 9.0)] {
                let a = p(x, y);
                stroke_rounded_rect(
                    pm,
                    a.0,
                    a.1,
                    4.4 * k,
                    4.4 * k,
                    1.2 * k,
                    w * 0.9,
                    color,
                    scale,
                    clip,
                );
            }
        }
        Glyph::Gear => {
            let c = p(8.0, 8.0);
            stroke_pts(
                pm,
                &arc_pts(c.0, c.1, 2.3 * k, 0.0, 360.0, 20),
                true,
                color,
                w,
                scale,
                clip,
            );
            for i in 0..8 {
                let a = (i as f32 * 45.0).to_radians();
                let (s, co) = a.sin_cos();
                stroke_pts(
                    pm,
                    &[
                        (c.0 + co * 4.4 * k, c.1 + s * 4.4 * k),
                        (c.0 + co * 6.2 * k, c.1 + s * 6.2 * k),
                    ],
                    false,
                    color,
                    w * 1.2,
                    scale,
                    clip,
                );
            }
        }
        Glyph::Bell => {
            stroke_pts(
                pm,
                &[
                    p(3.5, 11.5),
                    p(4.6, 9.6),
                    p(4.6, 7.0),
                    p(6.0, 4.0),
                    p(8.0, 3.2),
                    p(10.0, 4.0),
                    p(11.4, 7.0),
                    p(11.4, 9.6),
                    p(12.5, 11.5),
                ],
                true,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(6.8, 13.4), p(9.2, 13.4)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Clipboard => {
            let a = p(3.5, 3.0);
            stroke_rounded_rect(
                pm,
                a.0,
                a.1,
                9.0 * k,
                11.0 * k,
                1.6 * k,
                w,
                color,
                scale,
                clip,
            );
            let b = p(6.0, 1.8);
            fill_rounded_rect(pm, b.0, b.1, 4.0 * k, 2.6 * k, 1.0 * k, color, scale, clip);
        }
        Glyph::Reload | Glyph::Restart => {
            let c = p(8.0, 8.0);
            stroke_pts(
                pm,
                &arc_pts(c.0, c.1, 5.0 * k, -40.0, 270.0, 26),
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(11.4, 1.6), p(11.9, 4.6), p(9.0, 4.9)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Eyes => {
            for dx in [-3.0_f32, 3.0] {
                let s = p(8.0 + dx, 14.0);
                let c = p(8.0 + dx, 6.5);
                stroke_pts(pm, &[s, (c.0, c.1 + 3.0 * k)], false, color, w, scale, clip);
                fill_circle(pm, c.0, c.1, 2.4 * k, color, scale, clip);
            }
        }
        Glyph::Logout => {
            stroke_pts(
                pm,
                &[p(9.0, 3.0), p(3.5, 3.0), p(3.5, 13.0), p(9.0, 13.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(7.0, 8.0), p(14.0, 8.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(11.5, 5.5), p(14.0, 8.0), p(11.5, 10.5)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Power => {
            let c = p(8.0, 8.5);
            stroke_pts(
                pm,
                &arc_pts(c.0, c.1, 5.2 * k, -55.0, 235.0, 26),
                false,
                color,
                w * 1.1,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(8.0, 2.0), p(8.0, 8.0)],
                false,
                color,
                w * 1.1,
                scale,
                clip,
            );
        }
        Glyph::Terminal => {
            let a = p(2.0, 3.0);
            stroke_rounded_rect(
                pm,
                a.0,
                a.1,
                12.0 * k,
                10.0 * k,
                2.0 * k,
                w,
                color,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(5.0, 7.0), p(7.0, 8.5), p(5.0, 10.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(8.5, 10.5), p(11.0, 10.5)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Link => {
            stroke_pts(
                pm,
                &[p(6.5, 9.5), p(9.5, 6.5)],
                false,
                color,
                w,
                scale,
                clip,
            );
            let c1 = p(10.6, 5.4);
            stroke_pts(
                pm,
                &arc_pts(c1.0, c1.1, 2.6 * k, 135.0, 405.0, 16),
                false,
                color,
                w,
                scale,
                clip,
            );
            let c2 = p(5.4, 10.6);
            stroke_pts(
                pm,
                &arc_pts(c2.0, c2.1, 2.6 * k, -45.0, 225.0, 16),
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Hash => {
            stroke_pts(
                pm,
                &[p(6.0, 2.0), p(5.0, 14.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(11.0, 2.0), p(10.0, 14.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(2.5, 6.0), p(13.5, 6.0)],
                false,
                color,
                w,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(2.0, 10.5), p(13.0, 10.5)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Text => {
            for (y, x1) in [(4.0, 13.0), (7.0, 13.0), (10.0, 10.0), (13.0, 8.0)] {
                stroke_pts(pm, &[p(3.0, y), p(x1, y)], false, color, w, scale, clip);
            }
        }
        Glyph::Window | Glyph::App => {
            let a = p(2.0, 3.0);
            stroke_rounded_rect(
                pm,
                a.0,
                a.1,
                12.0 * k,
                10.0 * k,
                2.0 * k,
                w,
                color,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(2.0, 6.2), p(14.0, 6.2)],
                false,
                color,
                w,
                scale,
                clip,
            );
        }
        Glyph::Calc => {
            let a = p(3.0, 1.8);
            stroke_rounded_rect(
                pm,
                a.0,
                a.1,
                10.0 * k,
                12.4 * k,
                2.0 * k,
                w,
                color,
                scale,
                clip,
            );
            stroke_pts(
                pm,
                &[p(5.2, 4.6), p(10.8, 4.6)],
                false,
                color,
                w,
                scale,
                clip,
            );
            for (x, y) in [
                (5.6, 8.2),
                (8.0, 8.2),
                (10.4, 8.2),
                (5.6, 11.0),
                (8.0, 11.0),
                (10.4, 11.0),
            ] {
                let q = p(x, y);
                fill_circle(pm, q.0, q.1, 0.8 * k, color, scale, clip);
            }
        }
    }
}

/// Stable muted color for letter tiles.
fn tile_color(name: &str) -> Color {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h = (h ^ u32::from(b)).wrapping_mul(16777619);
    }
    let hue = (h % 360) as f32 / 360.0;
    crate::config::hsv_to_color(hue, 0.28, 0.42)
}

impl Renderer {
    /// Render the Spotlight mouth. Returns the standing-eyes anchor in the upper jaw.
    pub(super) fn render_launcher(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) -> Option<EyeAnchor> {
        let a = alpha.clamp(0.0, 1.0);
        let left = geom.left();
        let width = geom.width;
        let right = geom.right();
        let cx = geom.center_x;
        let font = state.config.appearance.font_family.clone();
        let primary = state.colors.text_primary;
        let secondary = state.colors.text_secondary;
        let view = state.launcher.view();

        let anchor = state.config.companion.enabled.then_some(EyeAnchor {
            cx,
            socket_y: JAW_TOP - 2.0,
            eye_scale: 1.42,
            curious_floor: match view {
                LauncherView::Calc => 0.55,
                _ => 0.0,
            },
            flip: 1.0,
        });

        let mouth_x = left + 16.0;
        let mouth_w = (width - 32.0).max(40.0);
        let mouth_y = JAW_TOP;
        let mouth_h = (geom.height - JAW_TOP - JAW_BOTTOM).max(0.0);

        let mut pm = self.pixmap.as_mut();

        // --- Mouth cavity ---
        if mouth_h > 6.0 {
            let r = 22.0_f32.min(mouth_h * 0.5);
            fill_rounded_rect(
                &mut pm,
                mouth_x,
                mouth_y,
                mouth_w,
                mouth_h,
                r,
                Color::from_rgba(0.0, 0.0, 0.0, 0.62 * a).unwrap_or(Color::BLACK),
                scale,
                clip,
            );
            stroke_rounded_rect(
                &mut pm,
                mouth_x + 0.5,
                mouth_y + 0.5,
                mouth_w - 1.0,
                mouth_h - 1.0,
                r,
                1.0,
                with_alpha(Color::WHITE, 0.07 * a),
                scale,
                clip,
            );
            // Lip bumps along the upper and lower edges (dotted stroke in shell color)
            let lip_col = with_alpha(state.colors.background_bottom, a);
            for y in [mouth_y, mouth_y + mouth_h] {
                let half = mouth_w * 0.29;
                let mut pb = PathBuilder::new();
                pb.move_to(cx - half, y);
                pb.line_to(cx + half, y);
                if let (Some(path), Some(dash)) =
                    (pb.finish(), StrokeDash::new(vec![0.0, 16.0], 0.0))
                {
                    let mut p = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    p.set_color(lip_col);
                    let s = Stroke {
                        width: 6.0,
                        line_cap: LineCap::Round,
                        dash: Some(dash),
                        ..Stroke::default()
                    };
                    pm.stroke_path(&path, &p, &s, Transform::from_scale(scale, scale), clip);
                }
            }
        }

        // --- Upper jaw: tab chips (left) + clock (right) ---
        let chip_y = 19.0;
        let chip_h = 22.0;
        let mut chip_x = left + 22.0;
        for tab in LauncherTab::ALL {
            let selected = state.launcher.tab == tab;
            let st = if selected {
                TextStyle::semibold(&font, 11.0, with_alpha(primary, a))
            } else {
                TextStyle::regular(&font, 11.0, with_alpha(secondary, 0.95 * a))
            };
            let tw = self.text.measure_width(tab.label(), &st);
            let cw = tw + 14.0;
            let hov = state.hovered_action == Some(HitAction::LauncherTab(tab));
            if selected || hov {
                fill_rounded_rect(
                    &mut pm,
                    chip_x,
                    chip_y,
                    cw,
                    chip_h,
                    chip_h * 0.5,
                    with_alpha(Color::WHITE, if selected { 0.10 } else { 0.05 } * a),
                    scale,
                    clip,
                );
            }
            self.text.draw_text_centered_y(
                &mut pm,
                tab.label(),
                chip_x + 7.0,
                chip_y,
                chip_h,
                scale,
                &st,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(chip_x, chip_y - 4.0, cw, chip_h + 8.0),
                    action: HitAction::LauncherTab(tab),
                });
            }
            chip_x += cw + 3.0;
        }
        {
            let st = TextStyle::semibold(&font, 12.0, with_alpha(primary, a));
            let w = self.text.measure_width(&state.clock_text, &st);
            self.text.draw_text_centered_y(
                &mut pm,
                &state.clock_text,
                right - 22.0 - w,
                chip_y,
                chip_h,
                scale,
                &st,
                clip,
            );
        }

        if mouth_h <= 24.0 {
            return anchor;
        }
        let content_alpha = (a * ((mouth_h - 24.0) / 60.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
        let row_x = left + 32.0;
        let row_w = (width - 64.0).max(40.0);

        // --- Search capsule (not in the power menu) ---
        let mut body_y = mouth_y + 10.0;
        if view != LauncherView::Power {
            let sy = mouth_y + 12.0;
            let sh = 38.0;
            fill_rounded_rect(
                &mut pm,
                row_x,
                sy,
                row_w,
                sh,
                sh * 0.5,
                with_alpha(Color::from_rgba8(18, 18, 22, 255), content_alpha),
                scale,
                clip,
            );
            stroke_rounded_rect(
                &mut pm,
                row_x + 0.5,
                sy + 0.5,
                row_w - 1.0,
                sh - 1.0,
                sh * 0.5,
                1.0,
                with_alpha(Color::WHITE, 0.08 * content_alpha),
                scale,
                clip,
            );
            let mut tx = row_x + 14.0;
            let raw = state.launcher.query.trim_start();
            let tag = if raw.starts_with('=') {
                Some("=")
            } else if raw.starts_with('>') || state.launcher.tab == LauncherTab::Commands {
                Some(">")
            } else {
                None
            };
            if let Some(tag) = tag {
                let st = TextStyle::semibold(
                    &font,
                    11.0,
                    with_alpha(Color::from_rgba8(11, 11, 13, 255), content_alpha),
                );
                let tw = self.text.measure_width(tag, &st);
                fill_rounded_rect(
                    &mut pm,
                    tx - 2.0,
                    sy + 10.0,
                    tw + 14.0,
                    18.0,
                    9.0,
                    with_alpha(Color::from_rgba8(236, 236, 240, 255), content_alpha),
                    scale,
                    clip,
                );
                self.text.draw_text_centered_y(
                    &mut pm,
                    tag,
                    tx + 5.0,
                    sy + 10.0,
                    18.0,
                    scale,
                    &st,
                    clip,
                );
                tx += tw + 20.0;
            } else {
                // magnifier
                let c = (tx + 5.0, sy + sh * 0.5 - 1.0);
                stroke_pts(
                    &mut pm,
                    &arc_pts(c.0, c.1, 4.2, 0.0, 360.0, 22),
                    true,
                    with_alpha(secondary, content_alpha),
                    1.5,
                    scale,
                    clip,
                );
                stroke_pts(
                    &mut pm,
                    &[(c.0 + 3.1, c.1 + 3.1), (c.0 + 6.4, c.1 + 6.4)],
                    false,
                    with_alpha(secondary, content_alpha),
                    1.5,
                    scale,
                    clip,
                );
                tx += 20.0;
            }
            let shown = raw.trim_start_matches(['=', '>']).trim_start();
            let max_q = (row_x + row_w - 70.0 - tx).max(40.0);
            let caret_x;
            if shown.is_empty() {
                let ph = match state.launcher.tab {
                    LauncherTab::Apps if tag == Some("=") => "ifade yaz… (12*7+3, sqrt(2), 18%)",
                    LauncherTab::Apps => "uygulama ara…  (= hesap, > komut)",
                    LauncherTab::Clipboard => "panoda ara…",
                    LauncherTab::Commands => "komut ara…",
                    LauncherTab::Power => "",
                };
                let st =
                    TextStyle::regular(&font, 13.5, with_alpha(secondary, 0.75 * content_alpha))
                        .with_max_width(max_q);
                caret_x = tx;
                self.text
                    .draw_text_centered_y(&mut pm, ph, tx + 4.0, sy, sh, scale, &st, clip);
            } else {
                let st = TextStyle::regular(&font, 14.0, with_alpha(primary, content_alpha))
                    .with_max_width(max_q);
                let w = self
                    .text
                    .draw_text_centered_y(&mut pm, shown, tx, sy, sh, scale, &st, clip);
                caret_x = tx + w + 1.5;
            }
            fill_rounded_rect(
                &mut pm,
                caret_x,
                sy + 11.0,
                1.6,
                16.0,
                0.8,
                with_alpha(primary, content_alpha),
                scale,
                clip,
            );
            let count_txt = if let Some(ref status) = state.launcher.status {
                status.clone()
            } else if view == LauncherView::List && !state.launcher.items.is_empty() {
                format!("{} sonuç", state.launcher.items.len())
            } else if state.launcher.tab == LauncherTab::Clipboard {
                format!("{} / 25", state.clipboard.len())
            } else {
                String::new()
            };
            if !count_txt.is_empty() {
                let st =
                    TextStyle::regular(&font, 11.0, with_alpha(secondary, 0.8 * content_alpha));
                let w = self.text.measure_width(&count_txt, &st);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &count_txt,
                    row_x + row_w - 14.0 - w,
                    sy,
                    sh,
                    scale,
                    &st,
                    clip,
                );
            }
            body_y = mouth_y + 10.0 + SEARCH_BLOCK;
        }

        // --- Body ---
        let mut grip_y: Option<f32> = None;
        match view {
            LauncherView::Calc => {
                let card_h = 108.0;
                fill_rounded_rect(
                    &mut pm,
                    row_x,
                    body_y,
                    row_w,
                    card_h,
                    14.0,
                    with_alpha(Color::WHITE, 0.07 * content_alpha),
                    scale,
                    clip,
                );
                if let Some(calc) = state.launcher.calc.clone() {
                    let (big, small) = match &calc.result {
                        Ok(v) => (v.clone(), calc.expr.replace('*', "×")),
                        Err(e) => ("…".to_string(), e.clone()),
                    };
                    let st = TextStyle::semibold(&font, 44.0, with_alpha(primary, content_alpha))
                        .with_max_width(row_w - 30.0);
                    let w = self.text.measure_width(&big, &st).min(row_w - 30.0);
                    self.text.draw_text(
                        &mut pm,
                        &big,
                        cx - w * 0.5,
                        body_y + 16.0,
                        scale,
                        &st,
                        clip,
                    );
                    let st2 = TextStyle::regular(&font, 12.0, with_alpha(secondary, content_alpha))
                        .with_max_width(row_w - 30.0);
                    let w2 = self.text.measure_width(&small, &st2).min(row_w - 30.0);
                    self.text.draw_text(
                        &mut pm,
                        &small,
                        cx - w2 * 0.5,
                        body_y + 76.0,
                        scale,
                        &st2,
                        clip,
                    );
                }
                grip_y = Some(body_y + card_h * 0.5);
                let mut hy = body_y + card_h + 14.0;
                if !state.launcher.calc_history.is_empty() {
                    let st =
                        TextStyle::regular(&font, 10.5, with_alpha(secondary, 0.7 * content_alpha));
                    self.text
                        .draw_text(&mut pm, "GEÇMİŞ", row_x + 14.0, hy, scale, &st, clip);
                    hy += 18.0;
                    let hist: Vec<(String, String)> = state
                        .launcher
                        .calc_history
                        .iter()
                        .take(3)
                        .cloned()
                        .collect();
                    for (e, v) in hist {
                        let st_e =
                            TextStyle::regular(&font, 12.0, with_alpha(secondary, content_alpha))
                                .with_max_width(row_w * 0.6);
                        self.text
                            .draw_text(&mut pm, &e, row_x + 14.0, hy, scale, &st_e, clip);
                        let st_v =
                            TextStyle::semibold(&font, 12.0, with_alpha(primary, content_alpha));
                        let w = self.text.measure_width(&v, &st_v);
                        self.text.draw_text(
                            &mut pm,
                            &v,
                            row_x + row_w - 14.0 - w,
                            hy,
                            scale,
                            &st_v,
                            clip,
                        );
                        hy += 22.0;
                    }
                }
            }
            LauncherView::Power => {
                let st = TextStyle::regular(&font, 12.0, with_alpha(secondary, content_alpha));
                let msg = "Ne yapalım?  Kapat / yeniden başlat ikinci ↵ ile onaylanır.";
                let w = self.text.measure_width(msg, &st).min(row_w);
                self.text.draw_text(
                    &mut pm,
                    msg,
                    cx - w * 0.5,
                    body_y + 2.0,
                    scale,
                    &st.with_max_width(row_w),
                    clip,
                );
                let armed = state.launcher.power_armed_progress();
                let items = state.launcher.items.clone();
                for (i, item) in items.iter().enumerate() {
                    let y = body_y + 24.0 + i as f32 * 52.0;
                    let h = 46.0;
                    let selected = i == state.launcher.selected;
                    let action = item.action.clone();
                    let is_armed = matches!((&armed, &action), (Some((p, _)), crate::launcher::LauncherAction::Power(q)) if p == q);
                    let bg = if is_armed {
                        with_alpha(Color::from_rgba8(241, 241, 244, 255), content_alpha)
                    } else if selected {
                        with_alpha(Color::WHITE, 0.10 * content_alpha)
                    } else {
                        with_alpha(Color::WHITE, 0.04 * content_alpha)
                    };
                    fill_rounded_rect(&mut pm, row_x, y, row_w, h, 14.0, bg, scale, clip);
                    let fg = if is_armed {
                        with_alpha(Color::from_rgba8(11, 11, 13, 255), content_alpha)
                    } else {
                        with_alpha(primary, content_alpha)
                    };
                    draw_glyph(
                        &mut pm,
                        item.glyph,
                        row_x + 24.0,
                        y + h * 0.5,
                        17.0,
                        fg,
                        scale,
                        clip,
                    );
                    let (title, sub) = if is_armed {
                        let left_s = armed.map(|(_, f)| f * 3.0).unwrap_or(0.0);
                        (
                            format!("{}?", item.title),
                            format!("Tekrar ↵ — {left_s:.1} sn içinde"),
                        )
                    } else {
                        (item.title.clone(), String::new())
                    };
                    let st_t = TextStyle::semibold(&font, 14.0, fg);
                    if sub.is_empty() {
                        self.text.draw_text_centered_y(
                            &mut pm,
                            &title,
                            row_x + 46.0,
                            y,
                            h,
                            scale,
                            &st_t,
                            clip,
                        );
                    } else {
                        self.text.draw_text(
                            &mut pm,
                            &title,
                            row_x + 46.0,
                            y + 5.0,
                            scale,
                            &st_t,
                            clip,
                        );
                        let st_s = TextStyle::regular(
                            &font,
                            11.0,
                            with_alpha(Color::from_rgba8(70, 70, 80, 255), content_alpha),
                        );
                        self.text.draw_text(
                            &mut pm,
                            &sub,
                            row_x + 46.0,
                            y + 24.0,
                            scale,
                            &st_s,
                            clip,
                        );
                        if let Some((_, f)) = armed {
                            fill_rounded_rect(
                                &mut pm,
                                row_x + 6.0,
                                y + h - 4.0,
                                (row_w - 12.0) * f,
                                2.5,
                                1.2,
                                with_alpha(
                                    Color::from_rgba8(11, 11, 13, 255),
                                    0.55 * content_alpha,
                                ),
                                scale,
                                clip,
                            );
                        }
                    }
                    if !is_armed {
                        let st_h = TextStyle::regular(
                            &font,
                            11.0,
                            with_alpha(secondary, 0.8 * content_alpha),
                        );
                        let w = self.text.measure_width(&item.subtitle, &st_h);
                        self.text.draw_text_centered_y(
                            &mut pm,
                            &item.subtitle,
                            row_x + row_w - 16.0 - w,
                            y,
                            h,
                            scale,
                            &st_h,
                            clip,
                        );
                    }
                    if selected {
                        grip_y = Some(y + h * 0.5);
                    }
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(row_x, y, row_w, h),
                            action: HitAction::LauncherRow(i),
                        });
                    }
                }
            }
            LauncherView::List => {
                if state.launcher.items.is_empty() {
                    let msg =
                        if state.launcher.tab == LauncherTab::Apps && state.launcher.apps_loading {
                            "Uygulamalar taranıyor…"
                        } else if state.launcher.tab == LauncherTab::Clipboard {
                            "Pano boş — kopyaladıkların burada birikir"
                        } else {
                            "Sonuç yok  ·  = hesapla  ·  > komut"
                        };
                    let st = TextStyle::regular(&font, 12.5, with_alpha(secondary, content_alpha));
                    let w = self.text.measure_width(msg, &st).min(row_w);
                    self.text.draw_text_centered_y(
                        &mut pm,
                        msg,
                        cx - w * 0.5,
                        body_y,
                        ROW_H,
                        scale,
                        &st,
                        clip,
                    );
                }
                let start = state.launcher.scroll;
                let end = (start + MAX_ROWS).min(state.launcher.items.len());
                let rows: Vec<(usize, crate::launcher::LauncherItem)> = (start..end)
                    .filter_map(|i| state.launcher.items.get(i).cloned().map(|it| (i, it)))
                    .collect();
                for (k, (i, item)) in rows.into_iter().enumerate() {
                    let y = body_y + k as f32 * (ROW_H + 2.0);
                    let selected = i == state.launcher.selected;
                    let hov = state.hovered_action == Some(HitAction::LauncherRow(i));
                    if selected || hov {
                        fill_rounded_rect(
                            &mut pm,
                            row_x,
                            y,
                            row_w,
                            ROW_H,
                            12.0,
                            with_alpha(
                                Color::WHITE,
                                if selected { 0.085 } else { 0.04 } * content_alpha,
                            ),
                            scale,
                            clip,
                        );
                    }
                    // Icon tile
                    let ix = row_x + 12.0;
                    let iy = y + (ROW_H - 30.0) * 0.5;
                    let icon = item
                        .icon_name
                        .as_deref()
                        .filter(|n| !n.is_empty())
                        .and_then(|n| self.app_icons.get(n).cloned());
                    if let Some(icon) = icon {
                        draw_tray_icon_rgba(
                            &mut pm,
                            &icon,
                            ix + 1.0,
                            iy + 1.0,
                            28.0,
                            content_alpha,
                            scale,
                            clip,
                        );
                    } else if item.icon_name.is_some() {
                        fill_rounded_rect(
                            &mut pm,
                            ix,
                            iy,
                            30.0,
                            30.0,
                            8.0,
                            with_alpha(tile_color(&item.title), content_alpha),
                            scale,
                            clip,
                        );
                        let letter: String = item
                            .title
                            .chars()
                            .find(|c| c.is_alphanumeric())
                            .unwrap_or('•')
                            .to_uppercase()
                            .collect();
                        let st = TextStyle::semibold(
                            &font,
                            13.0,
                            with_alpha(Color::WHITE, 0.92 * content_alpha),
                        );
                        let lw = self.text.measure_width(&letter, &st);
                        self.text.draw_text_centered_y(
                            &mut pm,
                            &letter,
                            ix + (30.0 - lw) * 0.5,
                            iy,
                            30.0,
                            scale,
                            &st,
                            clip,
                        );
                    } else {
                        fill_rounded_rect(
                            &mut pm,
                            ix,
                            iy,
                            30.0,
                            30.0,
                            8.0,
                            with_alpha(Color::WHITE, 0.055 * content_alpha),
                            scale,
                            clip,
                        );
                        draw_glyph(
                            &mut pm,
                            item.glyph,
                            ix + 15.0,
                            iy + 15.0,
                            16.0,
                            with_alpha(if selected { primary } else { secondary }, content_alpha),
                            scale,
                            clip,
                        );
                    }
                    // Title with highlighted matches (drawn run by run)
                    let tx0 = ix + 42.0;
                    let trailing_w = if selected {
                        34.0
                    } else if item.trailing.is_empty() {
                        0.0
                    } else {
                        54.0
                    };
                    let max_w = (row_x + row_w - tx0 - 14.0 - trailing_w).max(40.0);
                    let has_sub = !item.subtitle.is_empty();
                    let title_y = if has_sub {
                        y + 5.0
                    } else {
                        y + (ROW_H - 13.5 * 1.32) * 0.5
                    };
                    draw_highlighted(
                        &mut self.text,
                        &mut pm,
                        &item.title,
                        &item.highlight,
                        tx0,
                        title_y,
                        max_w,
                        &font,
                        with_alpha(
                            if selected {
                                primary
                            } else {
                                Color::from_rgba(
                                    primary.red(),
                                    primary.green(),
                                    primary.blue(),
                                    0.82,
                                )
                                .unwrap_or(primary)
                            },
                            content_alpha,
                        ),
                        with_alpha(Color::WHITE, content_alpha),
                        scale,
                        clip,
                    );
                    if has_sub {
                        let st = TextStyle::regular(
                            &font,
                            11.0,
                            with_alpha(secondary, 0.92 * content_alpha),
                        )
                        .with_max_width(max_w);
                        self.text.draw_text(
                            &mut pm,
                            &item.subtitle,
                            tx0,
                            y + 24.0,
                            scale,
                            &st,
                            clip,
                        );
                    }
                    if selected {
                        let kx = row_x + row_w - 34.0;
                        fill_rounded_rect(
                            &mut pm,
                            kx,
                            y + 12.0,
                            20.0,
                            20.0,
                            5.0,
                            with_alpha(Color::WHITE, 0.08 * content_alpha),
                            scale,
                            clip,
                        );
                        stroke_rounded_rect(
                            &mut pm,
                            kx + 0.5,
                            y + 12.5,
                            19.0,
                            19.0,
                            5.0,
                            1.0,
                            with_alpha(Color::WHITE, 0.12 * content_alpha),
                            scale,
                            clip,
                        );
                        let st =
                            TextStyle::semibold(&font, 11.0, with_alpha(primary, content_alpha));
                        self.text.draw_text_centered_y(
                            &mut pm,
                            "↵",
                            kx + 5.0,
                            y + 12.0,
                            20.0,
                            scale,
                            &st,
                            clip,
                        );
                        grip_y = Some(y + ROW_H * 0.5);
                    } else if !item.trailing.is_empty() {
                        let st = TextStyle::regular(
                            &font,
                            11.0,
                            with_alpha(secondary, 0.8 * content_alpha),
                        );
                        let w = self.text.measure_width(&item.trailing, &st);
                        self.text.draw_text_centered_y(
                            &mut pm,
                            &item.trailing,
                            row_x + row_w - 14.0 - w,
                            y,
                            ROW_H,
                            scale,
                            &st,
                            clip,
                        );
                    }
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(row_x, y, row_w, ROW_H),
                            action: HitAction::LauncherRow(i),
                        });
                    }
                }
                // Scroll hint
                if state.launcher.items.len() > MAX_ROWS {
                    let total = state.launcher.items.len() as f32;
                    let track_h = MAX_ROWS as f32 * (ROW_H + 2.0) - 8.0;
                    let thumb_h = (track_h * MAX_ROWS as f32 / total).max(18.0);
                    let thumb_y = body_y
                        + 4.0
                        + (track_h - thumb_h)
                            * (state.launcher.scroll as f32 / (total - MAX_ROWS as f32).max(1.0));
                    fill_rounded_rect(
                        &mut pm,
                        row_x + row_w + 4.0,
                        thumb_y,
                        3.0,
                        thumb_h,
                        1.5,
                        with_alpha(Color::WHITE, 0.18 * content_alpha),
                        scale,
                        clip,
                    );
                }
            }
        }

        // --- Pincers gripping the selected row (glide with a spring) ---
        if let Some(gy) = grip_y {
            if state.springs.claw_y.current < 1.0 {
                state.springs.claw_y.snap(gy);
            }
            state.springs.claw_y.set_target(gy);
            let y = state.springs.claw_y.current;
            let vel = state.springs.claw_y.velocity.abs();
            let open =
                (0.3 + (vel / 700.0).min(0.55) + 0.5 * state.springs.claw_snap.unit_clamped())
                    .min(1.0);
            let outline = with_alpha(Color::from_rgba8(236, 237, 242, 255), 0.95 * content_alpha);
            let fill = with_alpha(state.colors.background_bottom, content_alpha);
            // Pincers live in the mouth walls: palm just inside the wall, fingertips
            // pinching the selected row's edge (row inset = 16 px from the wall).
            for (side, wall_x) in [(-1.0_f32, mouth_x), (1.0_f32, mouth_x + mouth_w)] {
                let arm_from = wall_x + side * 12.0;
                let palm = (wall_x - side * 3.5, y);
                stroke_pts(
                    &mut pm,
                    &[(arm_from, y + 3.0), palm],
                    false,
                    outline,
                    5.0,
                    scale,
                    None,
                );
                stroke_pts(
                    &mut pm,
                    &[(arm_from, y + 3.0), palm],
                    false,
                    fill,
                    2.8,
                    scale,
                    None,
                );
                draw_pincer(
                    &mut pm,
                    palm,
                    (-side, 0.0),
                    1.32,
                    open,
                    fill,
                    outline,
                    scale,
                    None,
                );
            }
        }

        // --- Lower jaw: keyboard hints ---
        let hints: &[(&str, &str)] = match view {
            LauncherView::Calc => &[("↵", "kopyala"), ("Esc", "kapat")],
            LauncherView::Power => &[("↵ ↵", "onayla"), ("↑↓", "seç"), ("Esc", "vazgeç")],
            LauncherView::List => match state.launcher.tab {
                LauncherTab::Clipboard => &[
                    ("↵", "kopyala"),
                    ("Ctrl+P", "sabitle"),
                    ("Del", "sil"),
                    ("Tab", "sekme"),
                ],
                LauncherTab::Commands => &[("↵", "çalıştır"), ("Tab", "sekme"), ("Esc", "kapat")],
                _ => &[
                    ("↵", "aç"),
                    ("Tab", "pano"),
                    (">", "komut"),
                    ("=", "hesap"),
                    ("Esc", "kapat"),
                ],
            },
        };
        let hint_y = geom.height - JAW_BOTTOM;
        let key_st = TextStyle::semibold(&font, 10.5, with_alpha(primary, 0.9 * content_alpha));
        let lbl_st = TextStyle::regular(&font, 10.5, with_alpha(secondary, 0.9 * content_alpha));
        let mut total_w = 0.0;
        let mut parts = Vec::with_capacity(hints.len());
        for (k, l) in hints {
            let kw = self.text.measure_width(k, &key_st);
            let lw = self.text.measure_width(l, &lbl_st);
            parts.push((kw, lw));
            total_w += kw + 4.0 + lw + 14.0;
        }
        let mut hx = cx - (total_w - 14.0) * 0.5;
        for ((k, l), (kw, lw)) in hints.iter().zip(parts) {
            self.text.draw_text_centered_y(
                &mut pm,
                k,
                hx,
                hint_y,
                JAW_BOTTOM - 4.0,
                scale,
                &key_st,
                clip,
            );
            hx += kw + 4.0;
            self.text.draw_text_centered_y(
                &mut pm,
                l,
                hx,
                hint_y,
                JAW_BOTTOM - 4.0,
                scale,
                &lbl_st,
                clip,
            );
            hx += lw + 14.0;
        }

        anchor
    }
}

/// Draw `text` with the chars at `highlight` positions emphasized.
#[allow(clippy::too_many_arguments)]
fn draw_highlighted(
    text_r: &mut crate::render::text::TextRenderer,
    pm: &mut PixmapMut<'_>,
    text: &str,
    highlight: &[usize],
    x: f32,
    y: f32,
    max_w: f32,
    font: &str,
    base: Color,
    hi: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let base_st = TextStyle::regular(font, 13.5, base);
    if highlight.is_empty() {
        text_r.draw_text(pm, text, x, y, scale, &base_st.with_max_width(max_w), clip);
        return;
    }
    // Ellipsize first, then draw runs.
    let shown = text_r.ellipsize(text, &base_st, max_w);
    let chars: Vec<char> = shown.chars().collect();
    let mut runs: Vec<(String, bool)> = Vec::new();
    for (i, c) in chars.iter().enumerate() {
        let on = highlight.contains(&i);
        match runs.last_mut() {
            Some((s, flag)) if *flag == on => s.push(*c),
            _ => runs.push((c.to_string(), on)),
        }
    }
    let hi_st = TextStyle::semibold(font, 13.5, hi);
    let mut cx = x;
    for (s, on) in runs {
        let st = if on { hi_st } else { base_st };
        let w = text_r.measure_width(&s, &st);
        text_r.draw_text(pm, &s, cx, y, scale, &st, clip);
        cx += w;
    }
}
