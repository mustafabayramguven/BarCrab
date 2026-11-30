//! Crab anatomy shared by the notch renderer: the far-left RAM / far-right CPU
//! *crab arms* that hang from the shell's lower corners, and the pincers that grip
//! the selected Spotlight row.
//!
//! Everything is pure `tiny-skia` vector drawing, guarded against degenerate sizes.

use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Mask, Paint, PathBuilder, PixmapMut, Stroke, Transform,
};

use crate::config::with_alpha;
use crate::eyes::EyeBounds;

fn stroke_polyline(
    pixmap: &mut PixmapMut<'_>,
    pts: &[(f32, f32)],
    color: Color,
    width: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let Some((&first, rest)) = pts.split_first() else {
        return;
    };
    if rest.is_empty() || width <= 0.05 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(first.0, first.1);
    for &(x, y) in rest {
        pb.line_to(x, y);
    }
    if let Some(path) = pb.finish() {
        let mut p = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        p.set_color(color);
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &p,
            &stroke,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_ellipse_rot(
    pixmap: &mut PixmapMut<'_>,
    c: (f32, f32),
    rx: f32,
    ry: f32,
    dir: (f32, f32),
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    if rx <= 0.1 || ry <= 0.1 {
        return;
    }
    let n = (-dir.1, dir.0);
    let mut pb = PathBuilder::new();
    let steps = 24;
    for i in 0..=steps {
        let a = (i as f32 / steps as f32) * std::f32::consts::TAU;
        let (s, co) = a.sin_cos();
        let x = c.0 + dir.0 * rx * co + n.0 * ry * s;
        let y = c.1 + dir.1 * rx * co + n.1 * ry * s;
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    pb.close();
    if let Some(path) = pb.finish() {
        let mut p = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        p.set_color(color);
        pixmap.fill_path(
            &path,
            &p,
            FillRule::Winding,
            Transform::from_scale(scale, scale),
            clip,
        );
    }
}

fn normalize(v: (f32, f32)) -> (f32, f32) {
    let len = (v.0 * v.0 + v.1 * v.1).sqrt();
    if len < 1e-4 {
        (1.0, 0.0)
    } else {
        (v.0 / len, v.1 / len)
    }
}

/// Draw a crab pincer whose palm is centered at `palm` and whose fingers point along `dir`.
///
/// `open` in `0.0..=1.0` spreads the two fingers. Returns the painted bounds.
#[allow(clippy::too_many_arguments)]
pub fn draw_pincer(
    pixmap: &mut PixmapMut<'_>,
    palm: (f32, f32),
    dir: (f32, f32),
    size: f32,
    open: f32,
    fill: Color,
    outline: Color,
    scale: f32,
    clip: Option<&Mask>,
) -> EyeBounds {
    let k = size.clamp(0.3, 6.0);
    let open = open.clamp(0.0, 1.0);
    let d = normalize(dir);
    let n = (-d.1, d.0);
    let front = (palm.0 + d.0 * 3.6 * k, palm.1 + d.1 * 3.6 * k);

    // Palm (propodus)
    fill_ellipse_rot(pixmap, palm, 4.6 * k, 3.3 * k, d, outline, scale, clip);
    fill_ellipse_rot(pixmap, palm, 3.6 * k, 2.3 * k, d, fill, scale, clip);

    let mut bounds = EyeBounds {
        x0: palm.0 - 5.0 * k,
        y0: palm.1 - 5.0 * k,
        x1: palm.0 + 5.0 * k,
        y1: palm.1 + 5.0 * k,
    };

    // Two fingers (fixed pollex + movable dactyl) forming a "C" that opens with `open`.
    for side in [-1.0_f32, 1.0] {
        let spread = 2.6 * k + open * 2.8 * k;
        let tip_in = 0.55 * k + open * 2.1 * k;
        let a = (
            front.0 + n.0 * side * 1.5 * k,
            front.1 + n.1 * side * 1.5 * k,
        );
        let m = (
            front.0 + d.0 * 2.9 * k + n.0 * side * spread,
            front.1 + d.1 * 2.9 * k + n.1 * side * spread,
        );
        let t = (
            front.0 + d.0 * 6.0 * k + n.0 * side * tip_in,
            front.1 + d.1 * 6.0 * k + n.1 * side * tip_in,
        );
        // Sample the quadratic finger curve as a polyline for consistent round joins.
        let mut pts = Vec::with_capacity(10);
        for i in 0..=8 {
            let u = i as f32 / 8.0;
            let mu = 1.0 - u;
            pts.push((
                mu * mu * a.0 + 2.0 * mu * u * m.0 + u * u * t.0,
                mu * mu * a.1 + 2.0 * mu * u * m.1 + u * u * t.1,
            ));
        }
        stroke_polyline(pixmap, &pts, outline, 2.5 * k, scale, clip);
        for p in &pts {
            bounds.x0 = bounds.x0.min(p.0 - 2.0 * k);
            bounds.y0 = bounds.y0.min(p.1 - 2.0 * k);
            bounds.x1 = bounds.x1.max(p.0 + 2.0 * k);
            bounds.y1 = bounds.y1.max(p.1 + 2.0 * k);
        }
    }
    bounds
}

/// Countdown ring: a faint full track plus an arc for the remaining `frac` (clockwise from 12).
#[allow(clippy::too_many_arguments)]
pub fn draw_ring(
    pixmap: &mut PixmapMut<'_>,
    c: (f32, f32),
    r: f32,
    frac: f32,
    track: Color,
    fill: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let full: Vec<(f32, f32)> = (0..=36)
        .map(|i| {
            let a = (i as f32 / 36.0) * std::f32::consts::TAU;
            (c.0 + r * a.cos(), c.1 + r * a.sin())
        })
        .collect();
    stroke_polyline(pixmap, &full, track, 1.7, scale, clip);
    let f = frac.clamp(0.0, 1.0);
    if f > 0.005 {
        let n = ((36.0 * f).ceil() as usize).max(2);
        let arc: Vec<(f32, f32)> = (0..=n)
            .map(|i| {
                let a = -std::f32::consts::FRAC_PI_2
                    + (i as f32 / n as f32) * f * std::f32::consts::TAU;
                (c.0 + r * a.cos(), c.1 + r * a.sin())
            })
            .collect();
        stroke_polyline(pixmap, &arc, fill, 1.9, scale, clip);
    }
}

/// Visual parameters of one telemetry crab arm.
#[derive(Debug, Clone, Copy)]
pub struct CrabArm {
    /// Shoulder joint inside the shell's lower corner (logical px).
    pub shoulder: (f32, f32),
    /// `-1.0` = left arm (RAM), `+1.0` = right arm (CPU).
    pub side: f32,
    /// Smoothed load `0.0..=1.0` (fills the arm from the shoulder to the claw).
    pub level: f32,
    /// Fold the arm tight under the shell (DND / sleep) `0.0..=1.0`.
    pub tuck: f32,
    /// Extra claw opening from playful pokes / alerts `0.0..=1.0`.
    pub snap: f32,
    pub hovered: bool,
}

/// Draw one segmented crab arm hanging from the notch corner. Load fills the hollow
/// arm like a gauge, raises it slightly and spreads the pincer under heavy load.
#[allow(clippy::too_many_arguments)]
pub fn draw_crab_arm(
    pixmap: &mut PixmapMut<'_>,
    arm: &CrabArm,
    load_color: Color,
    shell_color: Color,
    alpha: f32,
    scale: f32,
) -> Option<EyeBounds> {
    if alpha <= 0.01 {
        return None;
    }
    let lvl = arm.level.clamp(0.0, 1.0);
    let tuck = arm.tuck.clamp(0.0, 1.0);
    let inward = -arm.side.signum();
    let raise = ((lvl - 0.55) / 0.45).clamp(0.0, 1.0);

    let s = arm.shoulder;
    // Elbow drops below the shell; heavy load lifts it, DND tucks it in.
    let elbow = (
        s.0 + inward * (3.0 + 2.0 * tuck),
        s.1 + 9.5 - 2.4 * raise - 4.5 * tuck,
    );
    // Wrist reaches inward under the shell like a crab holding its claws in front.
    let wrist = (
        elbow.0 + inward * (11.0 - 2.0 * tuck),
        elbow.1 + 1.4 - 3.0 * raise - 1.0 * tuck,
    );
    let claw_dir = normalize((inward, -0.18 - 0.35 * raise + 0.2 * tuck));
    let palm = (wrist.0 + claw_dir.0 * 4.2, wrist.1 + claw_dir.1 * 4.2);

    let bright = with_alpha(
        Color::from_rgba8(236, 237, 242, 255),
        if arm.hovered { 1.0 } else { 0.92 } * alpha,
    );
    let dim = with_alpha(
        Color::from_rgba8(150, 153, 165, 255),
        if arm.hovered { 0.62 } else { 0.46 } * alpha,
    );
    let shadow = Color::from_rgba(0.0, 0.0, 0.0, 0.34 * alpha).unwrap_or(Color::BLACK);
    let fill = with_alpha(load_color, alpha);
    let _ = shell_color;

    let path = [s, elbow, wrist];
    let tube = 4.0_f32;
    // Soft dark under-stroke keeps the limb legible over bright wallpapers
    stroke_polyline(pixmap, &path, shadow, tube + 1.8, scale, None);
    stroke_polyline(pixmap, &path, dim, tube, scale, None);

    // Gauge fill along the arm length (shoulder → wrist)
    let seg1 = ((elbow.0 - s.0).powi(2) + (elbow.1 - s.1).powi(2)).sqrt();
    let seg2 = ((wrist.0 - elbow.0).powi(2) + (wrist.1 - elbow.1).powi(2)).sqrt();
    let total = (seg1 + seg2).max(0.01);
    let filled = total * lvl;
    if lvl > 0.01 {
        let mut pts = vec![s];
        if filled <= seg1 {
            let t = (filled / seg1.max(0.01)).clamp(0.0, 1.0);
            pts.push((s.0 + (elbow.0 - s.0) * t, s.1 + (elbow.1 - s.1) * t));
        } else {
            pts.push(elbow);
            let t = ((filled - seg1) / seg2.max(0.01)).clamp(0.0, 1.0);
            pts.push((
                elbow.0 + (wrist.0 - elbow.0) * t,
                elbow.1 + (wrist.1 - elbow.1) * t,
            ));
        }
        stroke_polyline(pixmap, &pts, fill, tube, scale, None);
    }

    // Elbow knuckle
    fill_ellipse_rot(pixmap, elbow, 2.1, 2.1, (1.0, 0.0), bright, scale, None);

    // Pincer: opens wider under heavy load (or when poked)
    let open = (0.10 + 0.75 * raise + arm.snap).clamp(0.0, 1.0) * (1.0 - 0.6 * tuck);
    let palm_fill = if lvl >= 0.92 { fill } else { dim };
    let mut b = draw_pincer(
        pixmap, palm, claw_dir, 0.92, open, palm_fill, bright, scale, None,
    );
    for p in path {
        b.x0 = b.x0.min(p.0 - 3.5);
        b.y0 = b.y0.min(p.1 - 3.5);
        b.x1 = b.x1.max(p.0 + 3.5);
        b.y1 = b.y1.max(p.1 + 3.5);
    }
    b.is_valid().then_some(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    #[test]
    fn crab_arm_and_pincer_never_panic_and_stay_bounded() {
        let mut pm = Pixmap::new(200, 120).expect("pixmap");
        let mut m = pm.as_mut();
        for side in [-1.0_f32, 1.0] {
            for lvl in [-1.0_f32, 0.0, 0.3, 0.92, 1.0, 7.0] {
                for tuck in [0.0_f32, 1.0] {
                    let arm = CrabArm {
                        shoulder: (100.0, 30.0),
                        side,
                        level: lvl,
                        tuck,
                        snap: 2.0,
                        hovered: true,
                    };
                    let b = draw_crab_arm(&mut m, &arm, Color::WHITE, Color::BLACK, 1.0, 2.0)
                        .expect("bounds");
                    assert!(b.y1 > 30.0, "arm must hang below the shoulder");
                    assert!(b.width() < 60.0 && b.height() < 40.0);
                }
            }
        }
        let b = draw_pincer(
            &mut m,
            (50.0, 50.0),
            (0.0, 0.0),
            9.0,
            -3.0,
            Color::WHITE,
            Color::BLACK,
            1.0,
            None,
        );
        assert!(b.is_valid());
    }
}
