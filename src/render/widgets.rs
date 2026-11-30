//! Crisp anti-aliased vector icons, pills, sliders, equalizer bars, and segmented level blocks.

#![allow(clippy::too_many_arguments)]

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint,
    PathBuilder, PixmapMut, PixmapPaint, PixmapRef, Point, SpreadMode, Stroke, Transform,
};

use crate::config::with_alpha;
use crate::event::TrayIconRgba;
use crate::render::notch::build_rounded_rect;

/// Fill a rounded rectangle with optional clip mask.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    if color.alpha() <= 0.002 || w <= 0.0 || h <= 0.0 {
        return;
    }
    if let Some(path) = build_rounded_rect(x, y, w, h, radius) {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Stroke a rounded rectangle border.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    stroke_width: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    if color.alpha() <= 0.002 || w <= 0.0 || h <= 0.0 {
        return;
    }
    if let Some(path) = build_rounded_rect(x, y, w, h, radius) {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: stroke_width,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Fill a circle centered at `(cx, cy)`.
pub fn fill_circle(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    radius: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    if color.alpha() <= 0.002 || radius <= 0.0 {
        return;
    }
    if let Some(path) = PathBuilder::from_circle(cx, cy, radius) {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Draw a sleek spring-animated horizontal slider track, gradient fill, and hover thumb.
#[allow(clippy::too_many_arguments)]
pub fn draw_slider(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    cy: f32,
    w: f32,
    track_h: f32,
    value: f32,
    accent: Color,
    track_bg: Color,
    highlighted: bool,
    opacity: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let val = value.clamp(0.0, 1.0);
    let y = cy - track_h * 0.5;
    let r = track_h * 0.5;

    // Background track
    fill_rounded_rect(
        pixmap,
        x,
        y,
        w,
        track_h,
        r,
        with_alpha(track_bg, opacity),
        scale,
        clip,
    );

    // Filled progress bar with subtle horizontal sheen
    let fill_w = (w * val).max(if val > 0.005 { track_h } else { 0.0 });
    if fill_w > 0.5 {
        if let Some(path) = build_rounded_rect(x, y, fill_w, track_h, r) {
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            let end_col = lighten(accent, 0.16);
            if let Some(grad) = LinearGradient::new(
                Point::from_xy(x, cy),
                Point::from_xy(x + fill_w.max(1.0), cy),
                vec![
                    GradientStop::new(0.0, with_alpha(accent, opacity * 0.92)),
                    GradientStop::new(1.0, with_alpha(end_col, opacity)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                paint.shader = grad;
            } else {
                paint.set_color(with_alpha(accent, opacity));
            }
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::from_scale(scale, scale),
                clip,
            );
        }
    }

    // Subtle tactile thumb knob (expands gently when hovered/dragged)
    let thumb_r = if highlighted {
        track_h * 0.95
    } else {
        track_h * 0.72
    };
    let pad = thumb_r.min((w * 0.5).max(0.0));
    let lo = x + pad;
    let hi = (x + w - pad).max(lo);
    let thumb_x = (x + w * val).clamp(lo, hi);
    if highlighted {
        fill_circle(
            pixmap,
            thumb_x,
            cy,
            thumb_r + 2.5,
            with_alpha(accent, 0.25 * opacity),
            scale,
            clip,
        );
    }
    fill_circle(
        pixmap,
        thumb_x,
        cy,
        thumb_r,
        with_alpha(Color::WHITE, 0.95 * opacity),
        scale,
        clip,
    );
}

/// Draw discrete illuminated blocks for keyboard backlight levels (e.g., `1..=max` + off state).
#[allow(clippy::too_many_arguments)]
pub fn draw_discrete_blocks(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    cy: f32,
    w: f32,
    block_h: f32,
    level: u32,
    max: u32,
    accent: Color,
    inactive_bg: Color,
    hovered_level: Option<u32>,
    opacity: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let count = max.clamp(1, 10);
    let gap = 5.0;
    let total_gaps = gap * (count.saturating_sub(1) as f32);
    let seg_w = ((w - total_gaps) / count as f32).max(6.0);
    let y = cy - block_h * 0.5;
    let r = (block_h * 0.45).min(4.0);

    for i in 1..=count {
        let sx = x + (i - 1) as f32 * (seg_w + gap);
        let active = i <= level;
        let is_hov = hovered_level == Some(i);
        let col = if active {
            with_alpha(
                if is_hov {
                    lighten(accent, 0.14)
                } else {
                    accent
                },
                opacity,
            )
        } else if is_hov {
            with_alpha(Color::WHITE, 0.22 * opacity)
        } else {
            with_alpha(inactive_bg, opacity)
        };
        fill_rounded_rect(pixmap, sx, y, seg_w, block_h, r, col, scale, clip);
    }
}

/// Draw 5 crisp real-time audio-reactive equalizer bars driven by `levels` (`0.0..=1.0`).
pub fn draw_equalizer(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    cy: f32,
    levels: [f32; 5],
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let bar_w = 2.1;
    let gap = 1.7;
    let max_h = 12.5;
    let min_h = 2.6;

    for (i, &lvl) in levels.iter().enumerate() {
        let h = min_h + lvl.clamp(0.0, 1.0) * (max_h - min_h);
        let bx = x + i as f32 * (bar_w + gap);
        let by = cy - h * 0.5;
        fill_rounded_rect(pixmap, bx, by, bar_w, h, 1.05, color, scale, clip);
    }
}

/// Speaker / Muted icon centered at `(cx, cy)`.
pub fn draw_icon_speaker(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    muted: bool,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.5;
    let tx = Transform::from_scale(scale, scale);

    // Speaker body + cone
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s * 0.85, cy - s * 0.35);
    pb.line_to(cx - s * 0.42, cy - s * 0.35);
    pb.line_to(cx + s * 0.05, cy - s * 0.78);
    pb.line_to(cx + s * 0.05, cy + s * 0.78);
    pb.line_to(cx - s * 0.42, cy + s * 0.35);
    pb.line_to(cx - s * 0.85, cy + s * 0.35);
    pb.close();

    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, tx, clip);
    }

    let mut stroke_paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    stroke_paint.set_color(color);
    let stroke = Stroke {
        width: 1.5,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    if muted {
        // Crisp X slash
        let mut pb = PathBuilder::new();
        pb.move_to(cx + s * 0.28, cy - s * 0.35);
        pb.line_to(cx + s * 0.85, cy + s * 0.35);
        pb.move_to(cx + s * 0.85, cy - s * 0.35);
        pb.line_to(cx + s * 0.28, cy + s * 0.35);
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, &stroke_paint, &stroke, tx, clip);
        }
    } else {
        // Dual sound arcs
        let mut pb = PathBuilder::new();
        pb.move_to(cx + s * 0.32, cy - s * 0.36);
        pb.quad_to(cx + s * 0.56, cy, cx + s * 0.32, cy + s * 0.36);
        pb.move_to(cx + s * 0.58, cy - s * 0.62);
        pb.quad_to(cx + s * 0.94, cy, cx + s * 0.58, cy + s * 0.62);
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, &stroke_paint, &stroke, tx, clip);
        }
    }
}

/// Sun icon for internal laptop display brightness.
pub fn draw_icon_sun(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.5;
    fill_circle(pixmap, cx, cy, s * 0.44, color, scale, clip);

    let mut pb = PathBuilder::new();
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let (sin, cos) = angle.sin_cos();
        pb.move_to(cx + cos * s * 0.68, cy + sin * s * 0.68);
        pb.line_to(cx + cos * s * 0.95, cy + sin * s * 0.95);
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.4,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// External monitor icon for DDC/CI display brightness.
pub fn draw_icon_monitor(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let w = size * 0.94;
    let h = size * 0.64;
    stroke_rounded_rect(
        pixmap,
        cx - w * 0.5,
        cy - size * 0.44,
        w,
        h,
        2.0,
        1.4,
        color,
        scale,
        clip,
    );

    let mut pb = PathBuilder::new();
    let base_y = cy + size * 0.40;
    pb.move_to(cx, cy + size * 0.20);
    pb.line_to(cx, base_y);
    pb.move_to(cx - size * 0.28, base_y);
    pb.line_to(cx + size * 0.28, base_y);
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.4,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Keyboard backlight icon (sleek keycap bar + upward glow rays).
pub fn draw_icon_kbd_light(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.5;
    fill_rounded_rect(
        pixmap,
        cx - s * 0.78,
        cy + s * 0.16,
        s * 1.56,
        s * 0.42,
        1.4,
        color,
        scale,
        clip,
    );

    let mut pb = PathBuilder::new();
    // Center ray
    pb.move_to(cx, cy - s * 0.15);
    pb.line_to(cx, cy - s * 0.72);
    // Left angled ray
    pb.move_to(cx - s * 0.42, cy - s * 0.08);
    pb.line_to(cx - s * 0.72, cy - s * 0.52);
    // Right angled ray
    pb.move_to(cx + s * 0.42, cy - s * 0.08);
    pb.line_to(cx + s * 0.72, cy - s * 0.52);

    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.4,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Crescent moon icon for Do Not Disturb.
pub fn draw_icon_moon(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let r = size * 0.42;
    let mut pb = PathBuilder::new();
    // Smooth crescent using two cubic arcs
    pb.move_to(cx + r * 0.25, cy - r * 0.92);
    pb.cubic_to(
        cx - r * 0.88,
        cy - r * 0.82,
        cx - r * 0.88,
        cy + r * 0.82,
        cx + r * 0.35,
        cy + r * 0.88,
    );
    pb.cubic_to(
        cx - r * 0.22,
        cy + r * 0.48,
        cx - r * 0.22,
        cy - r * 0.48,
        cx + r * 0.25,
        cy - r * 0.92,
    );
    pb.close();

    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Battery icon with proportional inner fill.
pub fn draw_icon_battery(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    percent: u8,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let bw = size * 1.15;
    let bh = size * 0.64;
    let bx = cx - bw * 0.5 - 1.0;
    let by = cy - bh * 0.5;
    stroke_rounded_rect(pixmap, bx, by, bw, bh, 2.0, 1.2, color, scale, clip);
    // Terminal nub
    fill_rounded_rect(
        pixmap,
        bx + bw + 1.2,
        cy - bh * 0.22,
        1.8,
        bh * 0.44,
        0.9,
        color,
        scale,
        clip,
    );
    // Charge fill
    let frac = (percent as f32 / 100.0).clamp(0.0, 1.0);
    let inner_w = ((bw - 4.0) * frac).max(if percent > 0 { 1.5 } else { 0.0 });
    fill_rounded_rect(
        pixmap,
        bx + 2.0,
        by + 2.0,
        inner_w,
        bh - 4.0,
        1.0,
        color,
        scale,
        clip,
    );
}

/// Media playback icons: previous, play/pause, next.
pub fn draw_icon_media_prev(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.45;
    fill_rounded_rect(
        pixmap,
        cx - s,
        cy - s * 0.85,
        2.0,
        s * 1.7,
        1.0,
        color,
        scale,
        clip,
    );
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s + 2.5, cy);
    pb.line_to(cx + s, cy - s * 0.85);
    pb.line_to(cx + s, cy + s * 0.85);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

pub fn draw_icon_media_next(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.45;
    fill_rounded_rect(
        pixmap,
        cx + s - 2.0,
        cy - s * 0.85,
        2.0,
        s * 1.7,
        1.0,
        color,
        scale,
        clip,
    );
    let mut pb = PathBuilder::new();
    pb.move_to(cx + s - 2.5, cy);
    pb.line_to(cx - s, cy - s * 0.85);
    pb.line_to(cx - s, cy + s * 0.85);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

pub fn draw_icon_media_play_pause(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    playing: bool,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.46;
    if playing {
        fill_rounded_rect(
            pixmap,
            cx - s * 0.72,
            cy - s * 0.85,
            s * 0.5,
            s * 1.7,
            1.2,
            color,
            scale,
            clip,
        );
        fill_rounded_rect(
            pixmap,
            cx + s * 0.22,
            cy - s * 0.85,
            s * 0.5,
            s * 1.7,
            1.2,
            color,
            scale,
            clip,
        );
    } else {
        let mut pb = PathBuilder::new();
        pb.move_to(cx - s * 0.55, cy - s * 0.9);
        pb.line_to(cx + s * 0.9, cy);
        pb.line_to(cx - s * 0.55, cy + s * 0.9);
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            paint.set_color(color);
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::from_scale(scale, scale),
                clip,
            );
        }
    }
}

/// Wi-Fi signal icon (3 arcs + dot, dimmed by signal %, or slashed when disabled/disconnected).
pub fn draw_icon_wifi(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    signal: u8,
    connected: bool,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.5;
    let tx = Transform::from_scale(scale, scale);
    let base_y = cy + s * 0.56;

    // Base dot
    fill_circle(
        pixmap,
        cx,
        base_y,
        1.3,
        if connected {
            color
        } else {
            with_alpha(color, 0.35)
        },
        scale,
        clip,
    );

    let levels = [(s * 0.45, 20u8), (s * 0.80, 50u8), (s * 1.15, 78u8)];
    for (r, thresh) in levels {
        let active = connected && signal >= thresh;
        let col = if active {
            color
        } else {
            with_alpha(color, 0.25)
        };
        let mut pb = PathBuilder::new();
        pb.move_to(cx - r * 0.72, base_y - r * 0.52);
        pb.quad_to(cx, base_y - r * 1.08, cx + r * 0.72, base_y - r * 0.52);
        if let Some(path) = pb.finish() {
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            paint.set_color(col);
            let stroke = Stroke {
                width: 1.35,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, tx, clip);
        }
    }

    if !connected {
        let mut pb = PathBuilder::new();
        pb.move_to(cx - s * 0.75, cy - s * 0.65);
        pb.line_to(cx + s * 0.75, cy + s * 0.70);
        if let Some(path) = pb.finish() {
            let mut paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            paint.set_color(color);
            let stroke = Stroke {
                width: 1.4,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, tx, clip);
        }
    }
}

/// Minimal Ethernet icon.
pub fn draw_icon_ethernet(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let w = size * 0.86;
    let h = size * 0.68;
    stroke_rounded_rect(
        pixmap,
        cx - w * 0.5,
        cy - h * 0.5,
        w,
        h,
        2.0,
        1.3,
        color,
        scale,
        clip,
    );
    let mut pb = PathBuilder::new();
    for dx in [-2.2_f32, 0.0, 2.2] {
        pb.move_to(cx + dx, cy - h * 0.5 + 1.5);
        pb.line_to(cx + dx, cy - h * 0.5 + 4.0);
    }
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.1,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Crisp Bluetooth icon.
pub fn draw_icon_bluetooth(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.45;
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s * 0.55, cy - s * 0.45);
    pb.line_to(cx + s * 0.55, cy + s * 0.45);
    pb.line_to(cx, cy + s * 0.92);
    pb.line_to(cx, cy - s * 0.92);
    pb.line_to(cx + s * 0.55, cy - s * 0.45);
    pb.line_to(cx - s * 0.55, cy + s * 0.45);
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.35,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Sleek microphone icon with optional diagonal mute slash.
pub fn draw_icon_mic(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    muted: bool,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.5;
    let tx = Transform::from_scale(scale, scale);

    // Capsule body
    fill_rounded_rect(
        pixmap,
        cx - s * 0.34,
        cy - s * 0.85,
        s * 0.68,
        s * 1.05,
        s * 0.34,
        color,
        scale,
        clip,
    );

    // Cradle arc + stand
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s * 0.62, cy - s * 0.10);
    pb.cubic_to(
        cx - s * 0.62,
        cy + s * 0.58,
        cx + s * 0.62,
        cy + s * 0.58,
        cx + s * 0.62,
        cy - s * 0.10,
    );
    pb.move_to(cx, cy + s * 0.44);
    pb.line_to(cx, cy + s * 0.85);
    pb.move_to(cx - s * 0.36, cy + s * 0.85);
    pb.line_to(cx + s * 0.36, cy + s * 0.85);
    if muted {
        pb.move_to(cx - s * 0.80, cy - s * 0.72);
        pb.line_to(cx + s * 0.80, cy + s * 0.72);
    }

    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.35,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, tx, clip);
    }
}

/// Tiny padlock icon for secured Wi-Fi networks.
pub fn draw_icon_lock(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let s = size * 0.5;
    fill_rounded_rect(
        pixmap,
        cx - s * 0.65,
        cy - s * 0.12,
        s * 1.30,
        s * 0.96,
        1.5,
        color,
        scale,
        clip,
    );
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s * 0.40, cy - s * 0.12);
    pb.cubic_to(
        cx - s * 0.40,
        cy - s * 0.90,
        cx + s * 0.40,
        cy - s * 0.90,
        cx + s * 0.40,
        cy - s * 0.12,
    );
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(color);
        let stroke = Stroke {
            width: 1.25,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Minimal framed mountain wallpaper icon.
pub fn draw_icon_wallpaper(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let w = size * 0.95;
    let h = size * 0.72;
    let x = cx - w * 0.5;
    let y = cy - h * 0.5;
    stroke_rounded_rect(pixmap, x, y, w, h, 2.0, 1.3, color, scale, clip);
    fill_circle(pixmap, x + w * 0.72, y + h * 0.32, 1.3, color, scale, clip);
    let mut pb = PathBuilder::new();
    pb.move_to(x + 1.5, y + h - 1.5);
    pb.line_to(x + w * 0.36, y + h * 0.42);
    pb.line_to(x + w * 0.62, y + h * 0.72);
    pb.line_to(x + w * 0.78, y + h * 0.56);
    pb.line_to(x + w - 1.5, y + h - 1.5);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(with_alpha(color, 0.72));
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

/// Refined muted-saturation spectrum slider for picking a classy accent tint live.
pub fn draw_hue_bar(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    cy: f32,
    w: f32,
    track_h: f32,
    hue: f32,
    highlighted: bool,
    opacity: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let y = cy - track_h * 0.5;
    let r = track_h * 0.5;
    if let Some(path) = build_rounded_rect(x, y, w, track_h, r) {
        let stops: Vec<GradientStop> = (0..=6)
            .map(|i| {
                let pos = i as f32 / 6.0;
                let c = crate::config::hsv_to_color(pos, 0.34, 0.90);
                GradientStop::new(pos, with_alpha(c, opacity))
            })
            .collect();
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        if let Some(grad) = LinearGradient::new(
            Point::from_xy(x, cy),
            Point::from_xy(x + w.max(1.0), cy),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            paint.shader = grad;
        }
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }

    let thumb_r = if highlighted {
        track_h * 0.95
    } else {
        track_h * 0.75
    };
    let pad = thumb_r.min((w * 0.5).max(0.0));
    let lo = x + pad;
    let hi = (x + w - pad).max(lo);
    let thumb_x = (x + w * hue.clamp(0.0, 1.0)).clamp(lo, hi);
    fill_circle(
        pixmap,
        thumb_x,
        cy,
        thumb_r,
        with_alpha(Color::WHITE, 0.96 * opacity),
        scale,
        clip,
    );
}

/// Subtle lightened tint for gradient highlights.
#[inline]
pub fn lighten(c: Color, amount: f32) -> Color {
    let r = (c.red() + (1.0 - c.red()) * amount).clamp(0.0, 1.0);
    let g = (c.green() + (1.0 - c.green()) * amount).clamp(0.0, 1.0);
    let b = (c.blue() + (1.0 - c.blue()) * amount).clamp(0.0, 1.0);
    Color::from_rgba(r, g, b, c.alpha()).unwrap_or(c)
}

fn stroke_polyline(
    pixmap: &mut PixmapMut<'_>,
    segments: &[&[(f32, f32)]],
    width: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    if color.alpha() <= 0.002 {
        return;
    }
    let mut pb = PathBuilder::new();
    for seg in segments {
        let Some((&(x0, y0), rest)) = seg.split_first() else {
            continue;
        };
        pb.move_to(x0, y0);
        for &(x, y) in rest {
            pb.line_to(x, y);
        }
    }
    let Some(path) = pb.finish() else {
        return;
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(color);
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pixmap.stroke_path(
        &path,
        &paint,
        &stroke,
        Transform::from_scale(scale, scale),
        clip,
    );
}

/// Crisp vector chevron (`left = true` → `‹`, otherwise `›`) centered at `(cx, cy)`.
pub fn draw_icon_chevron(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    left: bool,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let h = size * 0.5;
    let w = size * 0.28;
    let (tip_x, tail_x) = if left {
        (cx - w, cx + w)
    } else {
        (cx + w, cx - w)
    };
    stroke_polyline(
        pixmap,
        &[&[(tail_x, cy - h), (tip_x, cy), (tail_x, cy + h)]],
        1.6,
        color,
        scale,
        clip,
    );
}

/// Crisp vector close cross (`×`) centered at `(cx, cy)`.
pub fn draw_icon_close(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let r = size * 0.5;
    stroke_polyline(
        pixmap,
        &[
            &[(cx - r, cy - r), (cx + r, cy + r)],
            &[(cx + r, cy - r), (cx - r, cy + r)],
        ],
        1.4,
        color,
        scale,
        clip,
    );
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    Color::from_rgba(
        a.red() + (b.red() - a.red()) * t,
        a.green() + (b.green() - a.green()) * t,
        a.blue() + (b.blue() - a.blue()) * t,
        a.alpha() + (b.alpha() - a.alpha()) * t,
    )
    .unwrap_or(a)
}

/// Map a system load percentage (`0..=100`) to a restrained monochrome-first bar fill color.
///
/// - Calm (`0–55%`): Clean theme accent (Platinum white in Obsidian — zero rainbow clutter).
/// - Moderate (`55–80%`): Smoothly warms toward refined amber.
/// - Heavy (`80–100%`): Smoothly transitions toward crisp coral-crimson.
pub fn meter_load_color(load_percent: f32, base_accent: Color) -> Color {
    let p = load_percent.clamp(0.0, 100.0);
    let amber = Color::from_rgba8(240, 184, 76, 255);
    let crimson = Color::from_rgba8(240, 96, 106, 255);
    if p <= 55.0 {
        base_accent
    } else if p <= 80.0 {
        lerp_color(base_accent, amber, (p - 55.0) / 25.0)
    } else {
        lerp_color(amber, crimson, (p - 80.0) / 20.0)
    }
}

/// Draw a sleek vertical rounded capsule telemetry bar (used at far left for RAM and far right for CPU).
pub fn draw_edge_meter_bar(
    pixmap: &mut PixmapMut<'_>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    level: f32,
    percent: f32,
    base_accent: Color,
    hovered: bool,
    alpha: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    if alpha <= 0.01 || w <= 0.5 || h <= 1.0 {
        return;
    }
    let radius = w * 0.5;
    let track_alpha = if hovered { 0.22 } else { 0.13 };
    let border_alpha = if hovered { 0.26 } else { 0.10 };
    fill_rounded_rect(
        pixmap,
        x,
        y,
        w,
        h,
        radius,
        with_alpha(Color::WHITE, track_alpha * alpha),
        scale,
        clip,
    );
    stroke_rounded_rect(
        pixmap,
        x + 0.3,
        y + 0.3,
        w - 0.6,
        h - 0.6,
        radius,
        0.65,
        with_alpha(Color::WHITE, border_alpha * alpha),
        scale,
        clip,
    );

    let lvl = level.clamp(0.0, 1.0);
    if lvl > 0.004 {
        let fill_h = (h * lvl).max(w).min(h);
        let fill_y = y + h - fill_h;
        let col = meter_load_color(percent, base_accent);
        fill_rounded_rect(
            pixmap,
            x,
            fill_y,
            w,
            fill_h,
            radius,
            with_alpha(col, if hovered { 1.0 } else { 0.94 } * alpha),
            scale,
            clip,
        );
    }
}

/// Draw a compact premultiplied RGBA system tray icon scaled cleanly into `(x, y, size, size)`.
pub fn draw_tray_icon_rgba(
    pixmap: &mut PixmapMut<'_>,
    icon: &TrayIconRgba,
    x: f32,
    y: f32,
    size: f32,
    opacity: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    if opacity <= 0.01 || icon.width == 0 || icon.height == 0 {
        return;
    }
    let Some(src) = PixmapRef::from_bytes(&icon.pixels, icon.width, icon.height) else {
        return;
    };
    let sx = (size / icon.width as f32) * scale;
    let sy = (size / icon.height as f32) * scale;
    let transform = Transform::from_scale(sx, sy).post_translate(x * scale, y * scale);
    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(0, 0, src, &paint, transform, clip);
}

/// Draw premultiplied RGBA pixels into a rounded rectangle (album covers, app icons).
pub fn draw_rgba_rounded(
    pixmap: &mut PixmapMut<'_>,
    icon: &TrayIconRgba,
    x: f32,
    y: f32,
    size: f32,
    radius: f32,
    opacity: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    if opacity <= 0.01 || icon.width == 0 || icon.height == 0 || size <= 0.5 {
        return;
    }
    let Some(src) = PixmapRef::from_bytes(&icon.pixels, icon.width, icon.height) else {
        return;
    };
    let Some(path) = build_rounded_rect(x, y, size, size, radius) else {
        return;
    };
    let sx = size / icon.width as f32;
    let sy = size / icon.height as f32;
    let pattern = tiny_skia::Pattern::new(
        src,
        tiny_skia::SpreadMode::Pad,
        FilterQuality::Bilinear,
        opacity.clamp(0.0, 1.0),
        Transform::from_scale(sx, sy).post_translate(x, y),
    );
    let paint = Paint {
        shader: pattern,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::from_scale(scale, scale),
        clip,
    );
}

/// Fill a rounded rectangle with an elliptical radial glow (`color` at the
/// centre fading to transparent at `rx`/`ry`). The glow never leaves the
/// rounded rect, so there are no hard rectangular edges.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_glow(
    pixmap: &mut PixmapMut<'_>,
    rect: (f32, f32, f32, f32),
    radius: f32,
    center: (f32, f32),
    rx: f32,
    ry: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let (x, y, w, h) = rect;
    if color.alpha() <= 0.002 || w <= 0.0 || h <= 0.0 || rx <= 0.5 || ry <= 0.5 {
        return;
    }
    let Some(path) = build_rounded_rect(x, y, w, h, radius) else {
        return;
    };
    let Some(shader) = tiny_skia::RadialGradient::new(
        tiny_skia::Point::from_xy(0.0, 0.0),
        0.0,
        tiny_skia::Point::from_xy(0.0, 0.0),
        1.0,
        vec![
            tiny_skia::GradientStop::new(0.0, color),
            tiny_skia::GradientStop::new(0.55, with_alpha_mul(color, 0.45)),
            tiny_skia::GradientStop::new(1.0, with_alpha_mul(color, 0.0)),
        ],
        tiny_skia::SpreadMode::Pad,
        Transform::from_scale(rx, ry).post_translate(center.0, center.1),
    ) else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::from_scale(scale, scale),
        clip,
    );
}

fn with_alpha_mul(c: Color, k: f32) -> Color {
    let mut c = c;
    c.set_alpha((c.alpha() * k).clamp(0.0, 1.0));
    c
}
