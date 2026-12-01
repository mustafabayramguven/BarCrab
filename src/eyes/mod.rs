//! Shared Concept D crab-eye rendering engine used by both the BarCrab Dynamic
//! Notch status bar and the `barcrab lock` Wayland lockscreen.
//!
//! Concept D = Concept B's shell logic + Concept C's oval capsule eyes:
//! - The notch is the crab's carapace; the eye sockets always sit on its lower edge.
//! - In the compact notch the stalked capsule eyes *hang* below the shell (`flip = 0`).
//! - In tall headers (Hub, Notification, Spotlight, lockscreen) the stalks swing 180°
//!   around the socket and the eyes *stand* upright (`flip = 1`).
//! - Snow-white vertical capsules with a horizontal obsidian band pupil, a pinpoint
//!   catchlight and a tiny ghost-crab horn at the distal tip.
//! - Blinking = the eye retracts into its socket; DND = stalks fold flat and the
//!   capsules lie down half-lidded; happy = upward crescent arcs.
//!
//! Everything is pure-CPU anti-aliased vector rendering via `tiny-skia` at any HiDPI scale,
//! and every dynamic range is guarded so no `clamp(min > max)` can ever panic.

use tiny_skia::{
    Color, FillRule, LineCap, Mask, Paint, Path, PathBuilder, PixmapMut, Stroke, Transform,
};

use crate::config::with_alpha;

/// Half distance between the two sockets (logical px at `eye_scale = 1`).
pub const SOCKET_DX: f32 = 13.0;
/// Visible stalk length from socket to capsule.
pub const STALK_LEN: f32 = 5.5;
/// Capsule half-width.
pub const CAP_RX: f32 = 4.8;
/// Capsule half-height (long axis).
pub const CAP_RY: f32 = 7.8;

/// Customizable palette for the crab eyes.
#[derive(Debug, Clone, Copy)]
pub struct EyeStyle {
    /// Capsule (eyeball) color, default snow-white.
    pub eye_color: Color,
    /// Horizontal band pupil color, default deep obsidian.
    pub pupil_color: Color,
    /// Pinpoint catchlight color.
    pub glint_color: Color,
    /// Eye stalk + horn color (slightly dimmer than the eye).
    pub stalk_color: Color,
    /// Fill color of the shell bump around a hanging socket (usually the notch's bottom color).
    /// `None` disables the bump (e.g. on the lockscreen).
    pub socket_fill: Option<Color>,
    /// Hairline rim color drawn along the socket bump / socket hole.
    pub socket_rim: Color,
}

impl Default for EyeStyle {
    fn default() -> Self {
        Self {
            eye_color: Color::from_rgba8(246, 247, 250, 255),
            pupil_color: Color::from_rgba8(9, 10, 13, 255),
            glint_color: Color::WHITE,
            stalk_color: Color::from_rgba8(205, 206, 213, 255),
            socket_fill: None,
            socket_rim: Color::from_rgba8(255, 255, 255, 22),
        }
    }
}

/// Complete expressive pose of the crab eyes for one animation frame.
#[derive(Debug, Clone, Copy)]
pub struct EyePose {
    /// Horizontal gaze in `-1.0` (far left) .. `+1.0` (far right).
    pub look_x: f32,
    /// Vertical gaze in `-1.0` (up) .. `0.0` (ahead) .. `+1.0` (down).
    pub look_y: f32,
    /// Blink = retraction into the socket (`0.0` open .. `1.0` fully retracted & shut).
    pub blink: f32,
    /// Sleepy / DND: stalks fold flat outward and the capsules lie down half-lidded.
    pub sleepy: f32,
    /// Curious: stalks stretch, band dilates, slight head tilt.
    pub curious: f32,
    /// Suspicious squint (wrong password).
    pub suspicious: f32,
    /// Joyful upward crescent eyes (`⌒ ⌒`).
    pub happy: f32,
    /// Whole-pair tilt in degrees (added to both stalks).
    pub head_tilt_deg: f32,
    /// Band pupil size multiplier (`< 1` startled/caffeinated, `> 1` dilated).
    pub pupil_scale: f32,
    /// Subtle breathing multiplier (`1.0` neutral).
    pub breath_scale: f32,
    /// `0.0` = eyes hang below the socket line, `1.0` = eyes stand upright above it.
    pub flip: f32,
    /// Stalk length multiplier (`1.0` normal, `> 1` alert / caffeine, `< 1` shy).
    pub stalk_extend: f32,
    /// Worried: stalks lean inward toward each other and the band looks up.
    pub worried: f32,
    /// Extra symmetric splay in degrees (positive = outward), used for wiggles & dances.
    pub splay_deg: f32,
}

impl Default for EyePose {
    fn default() -> Self {
        Self {
            look_x: 0.0,
            look_y: 0.0,
            blink: 0.0,
            sleepy: 0.0,
            curious: 0.0,
            suspicious: 0.0,
            happy: 0.0,
            head_tilt_deg: 0.0,
            pupil_scale: 1.0,
            breath_scale: 1.0,
            flip: 0.0,
            stalk_extend: 1.0,
            worried: 0.0,
            splay_deg: 0.0,
        }
    }
}

/// Logical bounding box of everything the eye engine painted (for damage & input regions).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EyeBounds {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl EyeBounds {
    fn empty() -> Self {
        Self {
            x0: f32::MAX,
            y0: f32::MAX,
            x1: f32::MIN,
            y1: f32::MIN,
        }
    }

    fn add(&mut self, x: f32, y: f32, pad: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.x0 = self.x0.min(x - pad);
        self.y0 = self.y0.min(y - pad);
        self.x1 = self.x1.max(x + pad);
        self.y1 = self.y1.max(y + pad);
    }

    pub fn is_valid(&self) -> bool {
        self.x1 > self.x0 && self.y1 > self.y0
    }

    pub fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
}

/// Distance from the socket line to the capsule center for a neutral pose (logical px).
/// Callers that position eyes by their visual center use this to place the socket.
pub fn crab_eye_reach(eye_scale: f32) -> f32 {
    (STALK_LEN + CAP_RY) * eye_scale.max(0.0)
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn rot(v: (f32, f32), deg: f32) -> (f32, f32) {
    let (s, c) = deg.to_radians().sin_cos();
    (v.0 * c - v.1 * s, v.0 * s + v.1 * c)
}

fn build_ellipse_path(cx: f32, cy: f32, rx: f32, ry: f32) -> Option<Path> {
    if rx <= 0.1 || ry <= 0.1 {
        return None;
    }
    let kx = rx * 0.552_284_8;
    let ky = ry * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(cx, cy - ry);
    pb.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    pb.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    pb.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    pb.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    pb.close();
    pb.finish()
}

/// Sutherland–Hodgman half-plane clip keeping the region below the line
/// `y >= line_base + slope * (x - ref_x)` (if `keep_below = true`) or above it.
fn clip_polygon_halfplane(
    poly: &[(f32, f32)],
    ref_x: f32,
    line_base: f32,
    slope: f32,
    keep_below: bool,
) -> Vec<(f32, f32)> {
    let Some(&last) = poly.last() else {
        return Vec::new();
    };
    if poly.len() < 3 {
        return Vec::new();
    }
    let sign = if keep_below { 1.0_f32 } else { -1.0_f32 };
    let signed_dist = |p: (f32, f32)| -> f32 { sign * (p.1 - (line_base + slope * (p.0 - ref_x))) };
    let mut out = Vec::with_capacity(poly.len() + 2);
    let mut prev = last;
    let mut prev_d = signed_dist(prev);
    for &curr in poly {
        let curr_d = signed_dist(curr);
        if (prev_d >= 0.0) != (curr_d >= 0.0) {
            let denom = prev_d - curr_d;
            if denom.abs() > 1e-6 {
                let t = (prev_d / denom).clamp(0.0, 1.0);
                out.push((
                    prev.0 + (curr.0 - prev.0) * t,
                    prev.1 + (curr.1 - prev.1) * t,
                ));
            }
        }
        if curr_d >= 0.0 {
            out.push(curr);
        }
        prev = curr;
        prev_d = curr_d;
    }
    out
}

/// Clip `subject` against a convex, counter- or clockwise `clipper` polygon.
fn clip_polygon_convex(subject: &[(f32, f32)], clipper: &[(f32, f32)]) -> Vec<(f32, f32)> {
    if subject.len() < 3 || clipper.len() < 3 {
        return Vec::new();
    }
    // Orientation of the clipper (positive area = counter-clockwise in y-down space).
    let mut area = 0.0_f32;
    for i in 0..clipper.len() {
        let a = clipper[i];
        let b = clipper[(i + 1) % clipper.len()];
        area += a.0 * b.1 - b.0 * a.1;
    }
    let orient = if area >= 0.0 { 1.0_f32 } else { -1.0_f32 };
    let mut out: Vec<(f32, f32)> = subject.to_vec();
    for i in 0..clipper.len() {
        if out.len() < 3 {
            return Vec::new();
        }
        let a = clipper[i];
        let b = clipper[(i + 1) % clipper.len()];
        let side = |p: (f32, f32)| orient * ((b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0));
        let input = std::mem::take(&mut out);
        let Some(&last) = input.last() else {
            return Vec::new();
        };
        let mut prev = last;
        let mut prev_s = side(prev);
        for &curr in &input {
            let curr_s = side(curr);
            if (prev_s >= 0.0) != (curr_s >= 0.0) {
                let denom = prev_s - curr_s;
                if denom.abs() > 1e-9 {
                    let t = (prev_s / denom).clamp(0.0, 1.0);
                    out.push((
                        prev.0 + (curr.0 - prev.0) * t,
                        prev.1 + (curr.1 - prev.1) * t,
                    ));
                }
            }
            if curr_s >= 0.0 {
                out.push(curr);
            }
            prev = curr;
            prev_s = curr_s;
        }
    }
    out
}

fn polygon_to_path(poly: &[(f32, f32)]) -> Option<Path> {
    let (&first, rest) = poly.split_first()?;
    if poly.len() < 3 {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(first.0, first.1);
    for &(x, y) in rest {
        pb.line_to(x, y);
    }
    pb.close();
    pb.finish()
}

fn fill_poly(
    pixmap: &mut PixmapMut<'_>,
    poly: &[(f32, f32)],
    color: Color,
    tx: Transform,
    clip: Option<&Mask>,
) {
    if let Some(path) = polygon_to_path(poly) {
        let mut p = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        p.set_color(color);
        pixmap.fill_path(&path, &p, FillRule::Winding, tx, clip);
    }
}

fn stroke_path(
    pixmap: &mut PixmapMut<'_>,
    path: &Path,
    color: Color,
    width: f32,
    tx: Transform,
    clip: Option<&Mask>,
) {
    let mut p = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    p.set_color(color);
    let stroke = Stroke {
        width: width.max(0.6),
        line_cap: LineCap::Round,
        ..Stroke::default()
    };
    pixmap.stroke_path(path, &p, &stroke, tx, clip);
}

/// Sample a rotated ellipse (`rx` along local x', `ry` along local y') into world points.
fn sample_rotated_ellipse(
    c: (f32, f32),
    rx: f32,
    ry: f32,
    xa: (f32, f32),
    ya: (f32, f32),
    steps: usize,
) -> Vec<(f32, f32)> {
    let steps = steps.max(12);
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let a = (i as f32 / steps as f32) * std::f32::consts::TAU;
        let (s, co) = a.sin_cos();
        pts.push((
            c.0 + xa.0 * rx * co + ya.0 * ry * s,
            c.1 + xa.1 * rx * co + ya.1 * ry * s,
        ));
    }
    pts
}

/// Sample an axis-aligned rounded rectangle (capsule-shaped band) into world points.
fn sample_band(cx: f32, cy: f32, w: f32, h: f32, steps_per_cap: usize) -> Vec<(f32, f32)> {
    let w = w.max(0.4);
    let h = h.max(0.4);
    let r = (h * 0.5).min(w * 0.5);
    let half_inner = (w * 0.5 - r).max(0.0);
    let n = steps_per_cap.max(4);
    let mut pts = Vec::with_capacity(n * 2 + 2);
    // Right cap (from top to bottom), then left cap (bottom to top).
    for i in 0..=n {
        let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (i as f32 / n as f32);
        pts.push((cx + half_inner + r * a.cos(), cy + r * a.sin()));
    }
    for i in 0..=n {
        let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (i as f32 / n as f32);
        pts.push((cx - half_inner + r * a.cos(), cy + r * a.sin()));
    }
    pts
}

/// Render the Concept D crab eyes.
///
/// `(cx, socket_y)` is the midpoint between both sockets on the shell's lower edge.
/// Returns the logical bounding box of all painted pixels.
#[allow(clippy::too_many_arguments)]
pub fn draw_crab_eyes(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    socket_y: f32,
    eye_scale: f32,
    pose: &EyePose,
    style: &EyeStyle,
    alpha: f32,
    scale: f32,
    clip: Option<&Mask>,
) -> Option<EyeBounds> {
    if alpha <= 0.01 || eye_scale <= 0.1 || !cx.is_finite() || !socket_y.is_finite() {
        return None;
    }
    let alpha = alpha.min(1.0);
    let es = (eye_scale * pose.breath_scale.clamp(0.85, 1.15)).clamp(0.35, 12.0);
    let lx = pose.look_x.clamp(-1.0, 1.0);
    let ly = pose.look_y.clamp(-1.0, 1.0);
    let blink = pose.blink.clamp(0.0, 1.0);
    let sleepy = pose.sleepy.clamp(0.0, 1.0);
    let curious = pose.curious.clamp(0.0, 1.0);
    let suspicious = pose.suspicious.clamp(0.0, 1.0);
    let happy = pose.happy.clamp(0.0, 1.0);
    let worried = pose.worried.clamp(0.0, 1.0);
    let flip = pose.flip.clamp(0.0, 1.0);
    let pupil_mul = pose.pupil_scale.clamp(0.4, 1.5);
    let extend = pose.stalk_extend.clamp(0.3, 2.0);
    let tilt = pose.head_tilt_deg.clamp(-35.0, 35.0);
    let splay_extra = pose.splay_deg.clamp(-40.0, 40.0);
    let hang_sign = 1.0 - 2.0 * flip; // +1 hanging, -1 standing

    let tx = Transform::from_scale(scale, scale);
    let segs = if es >= 2.5 { 40 } else { 26 };

    let eye_col = with_alpha(style.eye_color, alpha);
    let pupil_col = with_alpha(style.pupil_color, alpha);
    let glint_col = with_alpha(style.glint_color, 0.96 * alpha);
    let stalk_col = with_alpha(style.stalk_color, alpha);

    let mut bounds = EyeBounds::empty();

    // Lid amount (world-space upper lid) and lower squint.
    let lid = (sleepy * 0.52 * (1.0 - 0.5 * curious))
        .max(suspicious * 0.42)
        .max(worried * 0.12);
    let lower_squint = suspicious * 0.24 * (1.0 - blink);

    for side in [-1.0_f32, 1.0_f32] {
        let sx = cx + side * SOCKET_DX * es;
        let sy = socket_y;

        // --- Socket (shell bump while hanging, dark hole while standing) ---
        let bump_a = (1.0 - 2.0 * flip).clamp(0.0, 1.0);
        let hole_a = (2.0 * flip - 1.0).clamp(0.0, 1.0);
        if bump_a > 0.01 {
            if let Some(fill) = style.socket_fill {
                let brx = 5.6 * es;
                let bry = 3.6 * es;
                if let Some(bump) = build_ellipse_path(sx, sy - 0.6 * es, brx, bry) {
                    let mut p = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    p.set_color(with_alpha(fill, bump_a * alpha));
                    pixmap.fill_path(&bump, &p, FillRule::Winding, tx, None);
                }
                // Rim hairline along the lower half of the bump
                let mut pb = PathBuilder::new();
                pb.move_to(sx - brx, sy - 0.6 * es);
                pb.cubic_to(
                    sx - brx,
                    sy - 0.6 * es + bry * 0.55,
                    sx - brx * 0.55,
                    sy - 0.6 * es + bry,
                    sx,
                    sy - 0.6 * es + bry,
                );
                pb.cubic_to(
                    sx + brx * 0.55,
                    sy - 0.6 * es + bry,
                    sx + brx,
                    sy - 0.6 * es + bry * 0.55,
                    sx + brx,
                    sy - 0.6 * es,
                );
                if let Some(rim) = pb.finish() {
                    stroke_path(
                        pixmap,
                        &rim,
                        with_alpha(style.socket_rim, bump_a * alpha),
                        1.0 / scale.max(1.0),
                        tx,
                        None,
                    );
                }
                bounds.add(sx - brx, sy - bry, 1.0);
                bounds.add(sx + brx, sy + bry, 1.0);
            }
        }
        if hole_a > 0.01 {
            let hrx = 4.4 * es;
            let hry = 1.7 * es;
            if let Some(hole) = build_ellipse_path(sx, sy, hrx, hry) {
                let mut p = Paint {
                    anti_alias: true,
                    ..Paint::default()
                };
                p.set_color(
                    Color::from_rgba(0.0, 0.0, 0.0, 0.55 * hole_a * alpha).unwrap_or(Color::BLACK),
                );
                pixmap.fill_path(&hole, &p, FillRule::Winding, tx, clip);
                stroke_path(
                    pixmap,
                    &hole,
                    with_alpha(style.socket_rim, 1.6 * hole_a * alpha),
                    0.9 * es.min(2.0),
                    tx,
                    clip,
                );
            }
            bounds.add(sx - hrx, sy - hry, 1.0);
            bounds.add(sx + hrx, sy + hry, 1.0);
        }

        // --- Stalk angle ---
        let theta_flip = -side * 180.0 * flip;
        let theta_splay = -side * (7.0 + splay_extra) * hang_sign;
        let theta_swing = -lx * 15.0 * hang_sign;
        let theta_worried = side * 13.0 * worried * hang_sign;
        let raw = theta_flip + theta_splay + theta_swing + theta_worried + tilt;
        // DND fold: stalks lie flat outward (absolute angle -side*90, drooping slightly).
        // Only deep sleepiness folds the stalks; light half-lids (lockscreen "innocent"
        // look) keep them upright.
        let fold_t = ((sleepy - 0.45) / 0.55).clamp(0.0, 1.0);
        let fold_target = -side * (90.0 - 8.0 * hang_sign);
        let theta = lerp(raw, fold_target, fold_t * 0.86);

        let d = rot((0.0, 1.0), theta); // along stalk, away from socket
        let xa = rot((1.0, 0.0), theta); // capsule short axis

        let stalk_len = STALK_LEN
            * es
            * extend
            * (1.0 + 0.22 * curious)
            * (1.0 - 0.72 * blink)
            * (1.0 - 0.35 * fold_t);
        let ry =
            CAP_RY * es * (1.0 - 0.70 * blink) * (1.0 + 0.06 * curious) * (1.0 - 0.18 * fold_t);
        let rx = CAP_RX * es * (1.0 + 0.04 * curious);
        let capc = (sx + d.0 * (stalk_len + ry), sy + d.1 * (stalk_len + ry));

        // Stalk
        {
            let mut pb = PathBuilder::new();
            pb.move_to(sx, sy);
            pb.line_to(
                sx + d.0 * (stalk_len + ry * 0.4),
                sy + d.1 * (stalk_len + ry * 0.4),
            );
            if let Some(stalk) = pb.finish() {
                stroke_path(pixmap, &stalk, stalk_col, 2.0 * es, tx, None);
            }
        }

        // Happy crescents replace the capsule
        if happy >= 0.45 {
            let ht = ((happy - 0.45) / 0.55).clamp(0.0, 1.0);
            let w = rx * 1.15;
            let h = ry * (0.55 + 0.2 * ht);
            let mut pb = PathBuilder::new();
            pb.move_to(capc.0 - w, capc.1 + h * 0.25);
            pb.quad_to(capc.0, capc.1 - h * 1.05, capc.0 + w, capc.1 + h * 0.25);
            if let Some(arc) = pb.finish() {
                stroke_path(pixmap, &arc, eye_col, 2.5 * es, tx, None);
            }
            bounds.add(capc.0 - w, capc.1 - h, 2.0 * es);
            bounds.add(capc.0 + w, capc.1 + h * 0.4, 2.0 * es);
            bounds.add(sx, sy, 2.0 * es);
            continue;
        }

        // Capsule polygon (world space)
        let cap_poly = sample_rotated_ellipse(capc, rx, ry, xa, d, segs);
        // World-space extents of the rotated ellipse
        let ext_y = ((rx * xa.1).powi(2) + (ry * d.1).powi(2)).sqrt();
        let ext_x = ((rx * xa.0).powi(2) + (ry * d.0).powi(2)).sqrt();
        bounds.add(capc.0 - ext_x, capc.1 - ext_y, 1.5);
        bounds.add(capc.0 + ext_x, capc.1 + ext_y, 1.5);
        bounds.add(sx, sy, 1.5);

        // Upper lid / lower squint in world coordinates (inner corner slightly lower)
        let top_y = capc.1 - ext_y;
        let lid_base = top_y + 2.0 * ext_y * lid;
        let lid_slope = side * -0.17 * (1.0 + suspicious);
        let lower_base = capc.1 + ext_y - 2.0 * ext_y * lower_squint;

        let mut eye_poly = cap_poly.clone();
        if lid > 0.01 {
            eye_poly = clip_polygon_halfplane(&eye_poly, capc.0, lid_base, lid_slope, true);
        }
        if lower_squint > 0.01 {
            eye_poly = clip_polygon_halfplane(&eye_poly, capc.0, lower_base, 0.0, false);
        }
        fill_poly(pixmap, &eye_poly, eye_col, tx, clip_for_eye(clip, flip));

        // Lid hairline where the lid cuts the capsule
        if lid > 0.06 && eye_poly.len() >= 3 {
            let on_line: Vec<f32> = eye_poly
                .iter()
                .filter(|p| (p.1 - (lid_base + lid_slope * (p.0 - capc.0))).abs() < 0.05)
                .map(|p| p.0)
                .collect();
            if on_line.len() >= 2 {
                let lx0 = on_line.iter().copied().fold(f32::MAX, f32::min);
                let lx1 = on_line.iter().copied().fold(f32::MIN, f32::max);
                let mut pb = PathBuilder::new();
                pb.move_to(lx0, lid_base + lid_slope * (lx0 - capc.0));
                pb.line_to(lx1, lid_base + lid_slope * (lx1 - capc.0));
                if let Some(line) = pb.finish() {
                    stroke_path(
                        pixmap,
                        &line,
                        with_alpha(style.stalk_color, 0.55 * alpha),
                        0.7 * es,
                        tx,
                        clip_for_eye(clip, flip),
                    );
                }
            }
        }

        // Horn at the distal tip (ghost-crab style), hidden while retracting
        if blink < 0.45 && fold_t < 0.6 {
            let horn_a =
                (1.0 - blink / 0.45).clamp(0.0, 1.0) * (1.0 - fold_t / 0.6).clamp(0.0, 1.0);
            let tip = (capc.0 + d.0 * ry, capc.1 + d.1 * ry);
            let outward_sign = if xa.0 * side >= 0.0 { 1.0 } else { -1.0 };
            let o = (xa.0 * outward_sign, xa.1 * outward_sign);
            let start = (tip.0 - d.0 * 0.5 * es, tip.1 - d.1 * 0.5 * es);
            let ctrl = (
                tip.0 + d.0 * 2.6 * es + o.0 * 0.4 * es,
                tip.1 + d.1 * 2.6 * es + o.1 * 0.4 * es,
            );
            let end = (
                tip.0 + d.0 * 3.1 * es + o.0 * 2.9 * es,
                tip.1 + d.1 * 3.1 * es + o.1 * 2.9 * es,
            );
            let mut pb = PathBuilder::new();
            pb.move_to(start.0, start.1);
            pb.quad_to(ctrl.0, ctrl.1, end.0, end.1);
            if let Some(horn) = pb.finish() {
                stroke_path(
                    pixmap,
                    &horn,
                    with_alpha(style.stalk_color, horn_a * alpha),
                    1.1 * es,
                    tx,
                    None,
                );
            }
            bounds.add(end.0, end.1, 1.5 * es);
        }

        // Closed (retracted) eye: a soft curved lash line instead of the band
        if blink >= 0.72 {
            let w = ext_x * 0.72;
            let mut pb = PathBuilder::new();
            pb.move_to(capc.0 - w, capc.1);
            pb.quad_to(capc.0, capc.1 + ext_y * 0.75, capc.0 + w, capc.1);
            if let Some(line) = pb.finish() {
                stroke_path(pixmap, &line, pupil_col, 1.05 * es, tx, None);
            }
            continue;
        }

        // Horizontal obsidian band pupil, always horizontal in world space
        let band_h = (4.2 * es * pupil_mul * (1.0 + 0.08 * curious - 0.12 * suspicious))
            .min(ext_y * 1.2)
            .max(1.2 * es);
        let band_w = (7.4 * es * pupil_mul * (1.0 + 0.06 * curious))
            .min((ext_x * 2.0 - 1.4 * es).max(2.0 * es))
            .max(2.0 * es);
        let max_dx = (ext_x - band_w * 0.5 - 0.6 * es).max(0.0);
        let max_dy = (ext_y - band_h * 0.5 - 0.8 * es).max(0.0);
        let look_y_eff = (ly - 0.55 * worried).clamp(-1.0, 1.0);
        let bx = capc.0 + lx * max_dx;
        // Sleepy: the band sinks under the half-lid so it stays visible.
        let by = capc.1 + look_y_eff * max_dy * 0.62 + 0.4 * es + sleepy * ext_y * 0.42;
        let band = sample_band(bx, by, band_w, band_h, 8);
        let mut band_poly = clip_polygon_convex(&band, &cap_poly);
        if lid > 0.01 {
            band_poly = clip_polygon_halfplane(&band_poly, capc.0, lid_base, lid_slope, true);
        }
        if lower_squint > 0.01 {
            band_poly = clip_polygon_halfplane(&band_poly, capc.0, lower_base, 0.0, false);
        }
        fill_poly(pixmap, &band_poly, pupil_col, tx, clip_for_eye(clip, flip));

        // Pinpoint catchlight inside the band (upper-left)
        let gx = bx - band_w * 0.24;
        let gy = by - band_h * 0.12;
        let gr = 0.85 * es;
        let lid_y_here = lid_base + lid_slope * (gx - capc.0);
        if band_poly.len() >= 3 && (lid <= 0.01 || gy > lid_y_here + gr) {
            if let Some(glint) = build_ellipse_path(gx, gy, gr, gr) {
                let mut gp = Paint {
                    anti_alias: true,
                    ..Paint::default()
                };
                gp.set_color(glint_col);
                pixmap.fill_path(&glint, &gp, FillRule::Winding, tx, clip_for_eye(clip, flip));
            }
        }
    }

    bounds.is_valid().then_some(bounds)
}

/// Hanging eyes live outside the shell silhouette, so they ignore the notch clip;
/// standing eyes keep the clip so nothing leaks past rounded corners during morphs.
#[inline]
fn clip_for_eye(clip: Option<&Mask>, flip: f32) -> Option<&Mask> {
    if flip > 0.75 {
        clip
    } else {
        None
    }
}

/// Convenience wrapper used by the notch renderer.
#[allow(clippy::too_many_arguments)]
pub fn draw_crab_eyes_simple(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    socket_y: f32,
    eye_scale: f32,
    look_x: f32,
    look_y: f32,
    blink: f32,
    sleepy: f32,
    curious: f32,
    flip: f32,
    alpha: f32,
    scale: f32,
    clip: Option<&Mask>,
) -> Option<EyeBounds> {
    let pose = EyePose {
        look_x,
        look_y,
        blink,
        sleepy,
        curious,
        flip,
        head_tilt_deg: -6.0 * curious.clamp(0.0, 1.0),
        ..EyePose::default()
    };
    draw_crab_eyes(
        pixmap,
        cx,
        socket_y,
        eye_scale,
        &pose,
        &EyeStyle::default(),
        alpha,
        scale,
        clip,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    fn render(pose: EyePose, es: f32) -> (Pixmap, Option<EyeBounds>) {
        let mut pm = Pixmap::new(240, 160).expect("pixmap");
        let b = {
            let mut m = pm.as_mut();
            draw_crab_eyes(
                &mut m,
                120.0,
                60.0,
                es,
                &pose,
                &EyeStyle {
                    socket_fill: Some(Color::from_rgba8(10, 10, 12, 255)),
                    ..EyeStyle::default()
                },
                1.0,
                1.0,
                None,
            )
        };
        (pm, b)
    }

    #[test]
    fn hanging_eyes_paint_below_socket_and_standing_above() {
        let (_, hang) = render(EyePose::default(), 1.0);
        let hang = hang.expect("bounds");
        assert!(
            hang.y1 > 60.0 + 15.0,
            "hanging eyes must reach below the shell"
        );
        let (_, stand) = render(
            EyePose {
                flip: 1.0,
                ..EyePose::default()
            },
            1.0,
        );
        let stand = stand.expect("bounds");
        assert!(
            stand.y0 < 60.0 - 15.0,
            "standing eyes must rise above the socket"
        );
    }

    #[test]
    fn extreme_poses_never_panic() {
        for flip in [0.0, 0.3, 0.5, 0.7, 1.0] {
            for es in [0.35, 0.5, 1.0, 5.0, 11.0] {
                for (a, b) in [(-1.0, -1.0), (1.0, 1.0), (0.0, 0.0), (5.0, -7.0)] {
                    let pose = EyePose {
                        look_x: a,
                        look_y: b,
                        blink: (a * 0.5_f32).abs().min(1.0),
                        sleepy: (b * 0.3_f32).abs(),
                        curious: 1.0,
                        suspicious: 1.0,
                        happy: 0.0,
                        head_tilt_deg: 90.0,
                        pupil_scale: 3.0,
                        breath_scale: 2.0,
                        flip,
                        stalk_extend: 9.0,
                        worried: 1.0,
                        splay_deg: -90.0,
                    };
                    let _ = render(pose, es);
                    let _ = render(EyePose { happy: 1.0, ..pose }, es);
                }
            }
        }
    }

    #[test]
    fn blink_retracts_toward_socket() {
        let (_, open) = render(EyePose::default(), 1.0);
        let (_, shut) = render(
            EyePose {
                blink: 1.0,
                ..EyePose::default()
            },
            1.0,
        );
        assert!(shut.expect("b").y1 < open.expect("b").y1 - 8.0);
    }
}
