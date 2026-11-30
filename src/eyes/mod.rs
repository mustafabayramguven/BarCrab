//! Shared Concept B pure-white shadow-cat eye rendering engine used by both
//! the BarCrab Dynamic Notch status bar and `barcrab-lock` Wayland lockscreen.
//!
//! Pure-CPU anti-aliased vector rendering via `tiny-skia` at arbitrary HiDPI scale:
//! - Snow-white almond feline eyes (no eyebrows, no clutter)
//! - Vertical obsidian feline pupils with crisp pinpoint reflection
//! - Subtle 3D head-turn perspective foreshortening toward gaze direction
//! - Angled feline upper eyelid clipping for blinking, DND/privacy half-lids, and suspicious squints
//! - Warm upward crescent arcs (`happy`) for unlock celebration
//! - Playful head-tilt rotation and breathing micro-scale

use tiny_skia::{
    Color, FillRule, LineCap, Mask, Paint, Path, PathBuilder, PixmapMut, Stroke, Transform,
};

use crate::config::with_alpha;

/// Customizable visual palette for Concept B shadow-cat eyes.
#[derive(Debug, Clone, Copy)]
pub struct CatEyeStyle {
    /// Main eyeball sclera color (default snow-white `#F8FAFF`).
    pub eye_color: Color,
    /// Vertical feline pupil color (default deep obsidian `#090B10`).
    pub pupil_color: Color,
    /// Crisp pinpoint catchlight color (default pure white `#FFFFFF`).
    pub glint_color: Color,
}

impl Default for CatEyeStyle {
    fn default() -> Self {
        Self {
            eye_color: Color::from_rgba8(248, 250, 255, 255),
            pupil_color: Color::from_rgba8(9, 11, 16, 255),
            glint_color: Color::WHITE,
        }
    }
}

/// Complete expressive pose parameters for a single animation frame of Concept B eyes.
#[derive(Debug, Clone, Copy)]
pub struct CatEyePose {
    /// Horizontal gaze in `-1.0` (far left) .. `+1.0` (far right).
    pub look_x: f32,
    /// Vertical gaze in `-1.0` (looking up at ceiling) .. `0.0` (straight ahead) .. `+1.0` (looking down).
    pub look_y: f32,
    /// Natural blink closure (`0.0` open .. `1.0` fully shut).
    pub blink: f32,
    /// Relaxed / innocent half-closed angled feline eyelids (`0.0..=1.0`, used for DND & privacy look-away).
    pub sleepy: f32,
    /// Curious expression (`0.0..=1.0`, dilates pupils & widens eyes slightly).
    pub curious: f32,
    /// Suspicious / furrowed feline squint (`0.0..=1.0`, used on wrong password).
    pub suspicious: f32,
    /// Warm joyful upward curved crescent eyes (`0.0..=1.0`, used on unlock success).
    pub happy: f32,
    /// Whole-pair head-tilt angle in degrees (positive = clockwise, negative = counter-clockwise).
    pub head_tilt_deg: f32,
    /// Multiplier for pupil size (`1.0` normal, `< 1.0` startled/focused, `> 1.0` dilated/curious).
    pub pupil_scale: f32,
    /// Subtle uniform scale multiplier for organic idle breathing (`1.0` neutral).
    pub breath_scale: f32,
}

impl Default for CatEyePose {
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
        }
    }
}

impl CatEyePose {
    /// Construct the exact Concept B pose used inside the compact/expanded BarCrab notch.
    pub fn for_notch(
        look_x: f32,
        notch_look_y: f32,
        blink: f32,
        sleepy: f32,
        curious: f32,
    ) -> Self {
        // BarCrab notch passes `notch_look_y` in `0.0..=1.0` where `0.35` is neutral gaze.
        let ly = ((notch_look_y.clamp(0.0, 1.0) - 0.35) / 0.65).clamp(-1.0, 1.0);
        Self {
            look_x: look_x.clamp(-1.0, 1.0),
            look_y: ly,
            blink: blink.clamp(0.0, 1.0),
            sleepy: sleepy.clamp(0.0, 1.0),
            curious: curious.clamp(0.0, 1.0),
            suspicious: 0.0,
            happy: 0.0,
            head_tilt_deg: -7.5 * curious.clamp(0.0, 1.0),
            pupil_scale: 1.0,
            breath_scale: 1.0,
        }
    }
}

#[inline]
fn eval_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let mt = 1.0 - t;
    let mt2 = mt * mt;
    let t2 = t * t;
    let x = mt2 * mt * p0.0 + 3.0 * mt2 * t * p1.0 + 3.0 * mt * t2 * p2.0 + t2 * t * p3.0;
    let y = mt2 * mt * p0.1 + 3.0 * mt2 * t * p1.1 + 3.0 * mt * t2 * p2.1 + t2 * t * p3.1;
    (x, y)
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
/// `y >= line_base + slope * (x - ref_x)` (if `keep_below = true`) or above it (`keep_below = false`).
fn clip_polygon_halfplane(
    poly: &[(f32, f32)],
    ref_x: f32,
    line_base: f32,
    slope: f32,
    keep_below: bool,
) -> Vec<(f32, f32)> {
    if poly.len() < 3 {
        return Vec::new();
    }
    let sign = if keep_below { 1.0_f32 } else { -1.0_f32 };
    let signed_dist = |p: (f32, f32)| -> f32 { sign * (p.1 - (line_base + slope * (p.0 - ref_x))) };
    let mut out = Vec::with_capacity(poly.len() + 2);
    let mut prev = *poly.last().unwrap();
    let mut prev_d = signed_dist(prev);

    for &curr in poly {
        let curr_d = signed_dist(curr);
        let prev_in = prev_d >= 0.0;
        let curr_in = curr_d >= 0.0;

        if prev_in != curr_in {
            let denom = prev_d - curr_d;
            if denom.abs() > 1e-6 {
                let t = (prev_d / denom).clamp(0.0, 1.0);
                out.push((
                    prev.0 + (curr.0 - prev.0) * t,
                    prev.1 + (curr.1 - prev.1) * t,
                ));
            }
        }
        if curr_in {
            out.push(curr);
        }
        prev = curr;
        prev_d = curr_d;
    }
    out
}

fn polygon_to_path(poly: &[(f32, f32)]) -> Option<Path> {
    if poly.len() < 3 {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(poly[0].0, poly[0].1);
    for &(x, y) in &poly[1..] {
        pb.line_to(x, y);
    }
    pb.close();
    pb.finish()
}

/// Sample the signature Concept B snow-white shadow-cat almond silhouette.
///
/// `dir = -1.0` for the left eye (outer tip sweeps up-left), `+1.0` for the right eye (up-right).
fn sample_cat_eye_polygon(
    ex: f32,
    ey: f32,
    hw: f32,
    hh: f32,
    dir: f32,
    segs_per_half: usize,
) -> Vec<(f32, f32)> {
    let inner = (ex - dir * hw * 0.92, ey + hh * 0.24);
    let outer = (ex + dir * hw, ey - hh * 0.14);

    // Fuller vertical tangent at the inner shoulder + warm generous lower cheek matching Concept B
    let upper_c1 = (ex - dir * hw * 0.98, ey - hh * 1.06);
    let upper_c2 = (ex + dir * hw * 0.54, ey - hh * 1.24);
    let lower_c1 = (ex + dir * hw * 0.94, ey + hh * 0.96);
    let lower_c2 = (ex - dir * hw * 0.58, ey + hh * 1.22);

    let segs = segs_per_half.max(12);
    let mut pts = Vec::with_capacity(segs * 2);
    for i in 0..segs {
        let t = i as f32 / segs as f32;
        pts.push(eval_cubic(inner, upper_c1, upper_c2, outer, t));
    }
    for i in 0..segs {
        let t = i as f32 / segs as f32;
        pts.push(eval_cubic(outer, lower_c1, lower_c2, inner, t));
    }
    pts
}

fn sample_ellipse_polygon(cx: f32, cy: f32, rx: f32, ry: f32, steps: usize) -> Vec<(f32, f32)> {
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let angle = (i as f32 / steps as f32) * std::f32::consts::TAU;
        pts.push((cx + rx * angle.cos(), cy + ry * angle.sin()));
    }
    pts
}

/// Render Concept B shadow-cat eyes at `(cx, cy)` with full emotional & HiDPI support.
#[allow(clippy::too_many_arguments)]
pub fn draw_cat_eyes_posed(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    eye_scale: f32,
    pose: &CatEyePose,
    style: &CatEyeStyle,
    alpha: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    if alpha <= 0.01 || eye_scale <= 0.1 {
        return;
    }

    let es = (eye_scale * pose.breath_scale.clamp(0.85, 1.15)).clamp(0.35, 12.0);
    let lx = pose.look_x.clamp(-1.0, 1.0);
    let ly = pose.look_y.clamp(-1.0, 1.0);
    let blink = pose.blink.clamp(0.0, 1.0);
    let sleepy = pose.sleepy.clamp(0.0, 1.0);
    let curious = pose.curious.clamp(0.0, 1.0);
    let suspicious = pose.suspicious.clamp(0.0, 1.0);
    let happy = pose.happy.clamp(0.0, 1.0);
    let pupil_mul = pose.pupil_scale.clamp(0.55, 1.45);

    // Increase polygon smoothness automatically for giant lockscreen eyes (scale >= 2.0)
    let eye_segs = if es >= 2.5 { 28 } else { 16 };
    let pupil_segs = if es >= 2.5 { 36 } else { 24 };

    // Whole-pair gentle gaze shift + head-tilt rotation
    let gaze_cx = cx + lx * 2.2 * es;
    let gaze_cy = cy + ly * 1.4 * es;
    let tilt_deg = pose.head_tilt_deg.clamp(-24.0, 24.0);
    let tx = if tilt_deg.abs() > 0.05 {
        Transform::from_rotate_at(tilt_deg, gaze_cx, gaze_cy).post_scale(scale, scale)
    } else {
        Transform::from_scale(scale, scale)
    };

    let spacing = 11.4 * es;
    let base_hw = 7.6 * es;
    let base_hh = 6.1 * es;

    let white_col = with_alpha(style.eye_color, alpha);
    let pupil_col = with_alpha(style.pupil_color, alpha);
    let glint_col = with_alpha(style.glint_color, 0.96 * alpha);

    // Warm happy crescent eyes (used on Unlock Success!)
    if happy >= 0.45 {
        let happy_t = ((happy - 0.45) / 0.55).clamp(0.0, 1.0);
        for (dir, side_sign) in [(-1.0_f32, -1.0_f32), (1.0_f32, 1.0_f32)] {
            let ex = gaze_cx + side_sign * spacing;
            let ey = gaze_cy + 0.8 * es * happy_t;
            let hw = base_hw * 0.92;
            let arch_h = base_hh * (0.72 + 0.16 * happy_t);
            let mut pb = PathBuilder::new();
            let ix = ex - dir * hw * 0.88;
            let ox = ex + dir * hw * 0.92;
            pb.move_to(ix, ey + arch_h * 0.28);
            pb.quad_to(ex, ey - arch_h * 0.96, ox, ey + arch_h * 0.18);
            if let Some(arc) = pb.finish() {
                let mut paint = Paint {
                    anti_alias: true,
                    ..Paint::default()
                };
                paint.set_color(white_col);
                let stroke = Stroke {
                    width: (2.1 * es).max(1.6),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&arc, &paint, &stroke, tx, clip);
            }
        }
        return;
    }

    // Effective upper eyelid drop: sleepy half-lid, suspicious narrowed brow, or full blink
    let lid = blink
        .max(sleepy * 0.48 * (1.0 - 0.50 * curious))
        .max(suspicious * 0.42);
    // Suspicious wrong-password expression also slightly raises the lower cheek lid!
    let lower_squint = suspicious * 0.24 * (1.0 - blink);

    for (dir, side_sign) in [(-1.0_f32, -1.0_f32), (1.0_f32, 1.0_f32)] {
        // Subtle 3D perspective foreshortening when glancing sharply left or right
        let persp = 1.0 - 0.16 * (lx * dir).max(0.0);
        let hw = base_hw * persp;
        let hh = base_hh * (1.0 + 0.07 * curious);
        let ex = gaze_cx + side_sign * spacing;
        let ey = gaze_cy + (-0.40 * dir * curious);

        // Fully shut blink -> crisp upturned feline lash arcs
        if lid >= 0.88 {
            let mut pb = PathBuilder::new();
            let ix = ex - dir * hw * 0.78;
            let ox = ex + dir * hw * 0.86;
            pb.move_to(ix, ey + hh * 0.12);
            pb.quad_to(ex, ey + hh * 0.48, ox, ey - hh * 0.12);
            if let Some(arc) = pb.finish() {
                let mut paint = Paint {
                    anti_alias: true,
                    ..Paint::default()
                };
                paint.set_color(with_alpha(style.eye_color, 0.90 * alpha));
                let stroke = Stroke {
                    width: (1.6 * es).max(1.35),
                    line_cap: LineCap::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&arc, &paint, &stroke, tx, clip);
            }
            continue;
        }

        // Angled feline upper eyelid line:
        // - Sleepy / Blink: gently slopes down toward nose bridge (-dir * 0.17)
        // - Suspicious: steeper annoyed/furrowed inner angle (-dir * 0.30)
        let lid_slope = -dir * (0.17 + 0.16 * suspicious);
        let lid_base = (ey - hh * 1.04) + (2.04 * hh) * lid;
        let lower_base = (ey + hh * 1.05) - (1.45 * hh) * lower_squint;
        let lower_slope = dir * 0.06 * suspicious;

        // 1. Snow-white feline almond sclera
        let mut eye_poly = sample_cat_eye_polygon(ex, ey, hw, hh, dir, eye_segs);
        if lid > 0.01 {
            eye_poly = clip_polygon_halfplane(&eye_poly, ex, lid_base, lid_slope, true);
        }
        if lower_squint > 0.01 {
            eye_poly = clip_polygon_halfplane(&eye_poly, ex, lower_base, lower_slope, false);
        }
        let Some(eye_path) = polygon_to_path(&eye_poly) else {
            continue;
        };

        let mut wp = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        wp.set_color(white_col);
        pixmap.fill_path(&eye_path, &wp, FillRule::Winding, tx, clip);

        // 2. Crisp vertical obsidian feline pupil (dilates when curious, narrows slightly on squint,
        //    and naturally foreshortens vertically on extreme up/down gaze like a 3D eyeball)
        let vert_persp = 1.0 - 0.24 * ly.abs();
        let base_rx_ratio = (0.31 + 0.08 * curious - 0.05 * suspicious) * pupil_mul;
        let base_ry_ratio = (0.76 + 0.05 * curious - 0.06 * suspicious) * pupil_mul * vert_persp;
        let pupil_rx = (hw * base_rx_ratio).clamp(1.4 * es, (hw * 0.48).max(1.4 * es));
        let pupil_ry = (hh * base_ry_ratio).clamp(2.0 * es, (hh * 0.88).max(2.0 * es));
        let max_dx = (hw - pupil_rx - 1.35 * es).max(0.0);
        let max_dy = (hh - pupil_ry - 0.25 * es).max(0.0);
        let px = ex + lx * max_dx;
        let py = ey + ly * max_dy;

        let mut pupil_poly = sample_ellipse_polygon(px, py, pupil_rx, pupil_ry, pupil_segs);
        if lid > 0.01 {
            pupil_poly = clip_polygon_halfplane(&pupil_poly, ex, lid_base, lid_slope, true);
        }
        if lower_squint > 0.01 {
            pupil_poly = clip_polygon_halfplane(&pupil_poly, ex, lower_base, lower_slope, false);
        }
        if let Some(pupil_path) = polygon_to_path(&pupil_poly) {
            let mut pp = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            pp.set_color(pupil_col);
            pixmap.fill_path(&pupil_path, &pp, FillRule::Winding, tx, clip);

            // 3. Crisp white pinpoint catchlight inside the vertical black pupil
            let gx = px - pupil_rx * 0.12;
            let gy = py - pupil_ry * 0.34;
            let gr = 0.88 * es;
            let upper_y = if lid > 0.01 {
                lid_base + lid_slope * (gx - ex)
            } else {
                gy - 10.0 * es
            };
            let lower_y = if lower_squint > 0.01 {
                lower_base + lower_slope * (gx - ex)
            } else {
                gy + 10.0 * es
            };
            if gy > upper_y + gr * 0.85 && gy < lower_y - gr * 0.85 {
                if let Some(glint) = build_ellipse_path(gx, gy, gr, gr) {
                    let mut gp = Paint {
                        anti_alias: true,
                        ..Paint::default()
                    };
                    gp.set_color(glint_col);
                    pixmap.fill_path(&glint, &gp, FillRule::Winding, tx, clip);
                }
            }
        }
    }
}

/// Convenience wrapper preserving the exact v0.1.5 BarCrab notch call signature.
#[allow(clippy::too_many_arguments)]
pub fn draw_cat_eyes(
    pixmap: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    eye_scale: f32,
    look_x: f32,
    look_y: f32,
    blink: f32,
    sleepy: f32,
    curious: f32,
    alpha: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let pose = CatEyePose::for_notch(look_x, look_y, blink, sleepy, curious);
    draw_cat_eyes_posed(
        pixmap,
        cx,
        cy,
        eye_scale,
        &pose,
        &CatEyeStyle::default(),
        alpha,
        scale,
        clip,
    );
}
