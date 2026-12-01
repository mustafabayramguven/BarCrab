//! Concave cubic Bézier Dynamic Notch geometry, obsidian glass styling,
//! damage bounds calculation, and dynamic `wl_region` input mask computation.

use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Mask, Paint, Path, PathBuilder, PixmapMut,
    Point, SpreadMode, Stroke, Transform,
};

use crate::config::{with_alpha, ThemeColors};

/// Integer rectangle (either logical surface coordinates or buffer pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl IntRect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    /// Return the smallest rectangle containing both `self` and `other`.
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = (self.x + self.width).max(other.x + other.width);
        let y2 = (self.y + self.height).max(other.y + other.height);
        Self {
            x: x1,
            y: y1,
            width: (x2 - x1).max(0),
            height: (y2 - y1).max(0),
        }
    }

    /// Clamp rectangle to `(0..max_w, 0..max_h)`.
    pub fn clamp(self, max_w: i32, max_h: i32) -> Self {
        let max_w = max_w.max(0);
        let max_h = max_h.max(0);
        let x1 = self.x.clamp(0, max_w);
        let y1 = self.y.clamp(0, max_h);
        let x2 = (self.x + self.width).clamp(x1, max_w);
        let y2 = (self.y + self.height).clamp(y1, max_h);
        Self {
            x: x1,
            y: y1,
            width: x2 - x1,
            height: y2 - y1,
        }
    }

    /// Scale logical rectangle into physical buffer pixel coordinates.
    pub fn scale(self, factor: i32) -> Self {
        Self {
            x: self.x * factor,
            y: self.y * factor,
            width: self.width * factor,
            height: self.height * factor,
        }
    }
}

/// Logical notch geometry for the current animated frame.
#[derive(Debug, Clone, Copy)]
pub struct NotchGeometry {
    /// Horizontal center of the notch in logical canvas coordinates.
    pub center_x: f32,
    /// Body width between the left and right vertical notch walls.
    pub width: f32,
    /// Total height downward from the top screen edge (`y = 0`).
    pub height: f32,
    /// Bottom organic corner radius.
    pub corner_radius: f32,
    /// Upper concave Bézier wing fillet size.
    pub wing_radius: f32,
    /// Depth of the crab-shell lobes along the bottom edge (Hub); `0` = straight edge.
    pub scallop: f32,
}

impl NotchGeometry {
    /// Left inner wall X coordinate.
    #[inline]
    pub fn left(&self) -> f32 {
        self.center_x - self.width * 0.5
    }

    /// Right inner wall X coordinate.
    #[inline]
    pub fn right(&self) -> f32 {
        self.center_x + self.width * 0.5
    }

    /// Clamped `(corner_radius, wing_radius)` that never self-intersect regardless of spring bounds.
    pub fn clamped_radii(&self) -> (f32, f32) {
        let h = self.height.max(12.0);
        let w = self.width.max(32.0);
        let max_r = (h * 0.52).min(w * 0.45).max(4.0);
        let r = self.corner_radius.clamp(4.0, max_r);
        // Keep wing <= h - r so the vertical wall between wing end and corner start never inverts.
        let max_wing = (h - r).min(h * 0.46).max(4.0);
        let wing = self.wing_radius.clamp(4.0, max_wing);
        (r, wing)
    }

    /// Compute the logical bounding box of the rendered notch including wings and outer soft shadow.
    pub fn logical_paint_bounds(&self) -> IntRect {
        let (_, wing) = self.clamped_radii();
        let shadow_pad = 12.0;
        let x1 = (self.left() - wing - shadow_pad).floor() as i32;
        let x2 = (self.right() + wing + shadow_pad).ceil() as i32;
        let y2 = (self.height + self.scallop.max(0.0) + shadow_pad + 2.0).ceil() as i32;
        IntRect::new(x1, 0, (x2 - x1).max(0), y2.max(0))
    }

    /// Compute exact logical `wl_region` input rectangles matching the visible notch silhouette.
    ///
    /// Transparent areas outside these rectangles pass all pointer events through to windows below.
    pub fn input_rects(&self) -> [IntRect; 2] {
        let (_, wing) = self.clamped_radii();
        // Main notch body
        let body_x = self.left().floor() as i32;
        let body_w = self.width.ceil() as i32;
        let body_h = self.height.ceil() as i32;

        // Upper concave wing band (slightly inset so pointer feels crisp on the curved fillet)
        let wing_inset = (wing * 0.65).round() as i32;
        let wing_x = body_x - wing_inset;
        let wing_w = body_w + wing_inset * 2;
        let wing_h = (wing * 0.55).ceil().max(4.0) as i32;

        [
            IntRect::new(body_x, 0, body_w.max(1), body_h.max(1)),
            IntRect::new(wing_x, 0, wing_w.max(1), wing_h.max(1)),
        ]
    }
}

/// Build the closed notch silhouette path with concave cubic Bézier upper wings
/// and organic squircle-like rounded bottom corners.
pub fn build_notch_path(geom: &NotchGeometry) -> Option<Path> {
    let left = geom.left();
    let right = geom.right();
    let h = geom.height.max(12.0);
    let (r, wing) = geom.clamped_radii();

    // Control handle factors tuned for Apple-grade continuous-curvature feel:
    // - Wing tangent is strictly horizontal at y=0 and strictly vertical at x=left/right.
    // - Bottom corner factor 0.62 yields an organic squircle-like curve without self-intersection.
    let wing_ctrl = 0.36;
    let corner_ctrl = 1.0 - 0.62;

    let mut pb = PathBuilder::new();
    pb.move_to(left - wing, 0.0);
    pb.line_to(right + wing, 0.0);

    // Right concave upper wing fillet
    pb.cubic_to(
        right + wing * wing_ctrl,
        0.0,
        right,
        wing * wing_ctrl,
        right,
        wing,
    );

    // Right vertical wall
    pb.line_to(right, h - r);

    // Bottom-right organic rounded corner
    pb.cubic_to(
        right,
        h - r * corner_ctrl,
        right - r * corner_ctrl,
        h,
        right - r,
        h,
    );

    // Bottom edge (straight, or crab-shell lobes in the Hub)
    scallop_edge(&mut pb, right - r, left + r, h, geom.scallop);

    // Bottom-left organic rounded corner
    pb.cubic_to(
        left + r * corner_ctrl,
        h,
        left,
        h - r * corner_ctrl,
        left,
        h - r,
    );

    // Left vertical wall
    pb.line_to(left, wing);

    // Left concave upper wing fillet
    pb.cubic_to(
        left,
        wing * wing_ctrl,
        left - wing * wing_ctrl,
        0.0,
        left - wing,
        0.0,
    );

    pb.close();
    pb.finish()
}

/// Build the open inner rim highlight path (excludes the top monitor edge `y = 0`
/// so the notch remains visually fused to the top bezel).
pub fn build_rim_path(geom: &NotchGeometry, inset: f32) -> Option<Path> {
    let left = geom.left() + inset;
    let right = geom.right() - inset;
    let h = (geom.height - inset).max(11.0);
    let (r_raw, wing_raw) = geom.clamped_radii();
    let r = (r_raw - inset).max(3.0);
    let wing = (wing_raw + inset * 0.35).min((h - r).max(3.0));

    let wing_ctrl = 0.36;
    let corner_ctrl = 1.0 - 0.62;

    let mut pb = PathBuilder::new();
    pb.move_to(right + wing, 0.0);
    pb.cubic_to(
        right + wing * wing_ctrl,
        0.0,
        right,
        wing * wing_ctrl,
        right,
        wing,
    );
    pb.line_to(right, h - r);
    pb.cubic_to(
        right,
        h - r * corner_ctrl,
        right - r * corner_ctrl,
        h,
        right - r,
        h,
    );
    scallop_edge(&mut pb, right - r, left + r, h, geom.scallop);
    pb.cubic_to(
        left + r * corner_ctrl,
        h,
        left,
        h - r * corner_ctrl,
        left,
        h - r,
    );
    pb.line_to(left, wing);
    pb.cubic_to(
        left,
        wing * wing_ctrl,
        left - wing * wing_ctrl,
        0.0,
        left - wing,
        0.0,
    );
    pb.finish()
}

/// Bottom edge from `x_from` (right) to `x_to` (left) at height `h`: a straight line, or
/// shallow lobes hanging `depth` px below it like the rim of a crab shell.
fn scallop_edge(pb: &mut PathBuilder, x_from: f32, x_to: f32, h: f32, depth: f32) {
    let span = x_from - x_to;
    if depth < 0.5 || span < 60.0 {
        pb.line_to(x_to, h);
        return;
    }
    let n = (span / 56.0).round().clamp(3.0, 15.0) as usize;
    let step = span / n as f32;
    for i in 0..n {
        let a = x_from - step * i as f32;
        let b = a - step;
        pb.quad_to((a + b) * 0.5, h + depth * 2.0, b, h);
    }
}

/// Paint the complete obsidian notch shell (soft outer shadow, vertical sheen fill,
/// 1px crisp inner rim highlight, and optional tinted accent glow).
///
/// Returns the built clip path (in logical space) so callers can create a clip mask if needed.
pub fn paint_notch_shell(
    pixmap: &mut PixmapMut<'_>,
    geom: &NotchGeometry,
    colors: &ThemeColors,
    scale: f32,
    accent_glow: Option<(Color, f32)>,
) -> Option<Mask> {
    let path = build_notch_path(geom)?;
    let tx = Transform::from_scale(scale, scale);

    // 1. Subtle multi-pass soft outer drop shadow for legibility over bright wallpapers
    for (offset_y, spread, alpha) in [(3.0_f32, 4.5_f32, 0.14_f32), (1.5, 2.2, 0.18)] {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba(0.0, 0.0, 0.0, alpha).unwrap());
        paint.anti_alias = true;
        let stroke = Stroke {
            width: spread,
            ..Stroke::default()
        };
        let shadow_tx = Transform::from_translate(0.0, offset_y).post_scale(scale, scale);
        pixmap.stroke_path(&path, &paint, &stroke, shadow_tx, None);
    }

    // 2. Deep translucent obsidian vertical gradient fill
    let mut fill_paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    if let Some(grad) = LinearGradient::new(
        Point::from_xy(geom.center_x, 0.0),
        Point::from_xy(geom.center_x, geom.height.max(1.0)),
        vec![
            GradientStop::new(0.0, colors.background),
            GradientStop::new(1.0, colors.background_bottom),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        fill_paint.shader = grad;
    } else {
        fill_paint.set_color(colors.background);
    }
    pixmap.fill_path(&path, &fill_paint, FillRule::Winding, tx, None);

    // Build interior clip mask so inner rim & glows stay razor-clean inside the notch silhouette.
    let mut clip_mask = Mask::new(pixmap.width(), pixmap.height());
    if let Some(mask) = clip_mask.as_mut() {
        mask.fill_path(&path, FillRule::Winding, true, tx);
    }

    // 3. Optional subtle top/bottom accent wash (e.g., critical notification or active media/OSD)
    if let Some((glow_color, strength)) = accent_glow {
        if strength > 0.01 {
            let mut glow_paint = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            if let Some(grad) = LinearGradient::new(
                Point::from_xy(geom.left(), 0.0),
                Point::from_xy(geom.left() + geom.width * 0.55, geom.height),
                vec![
                    GradientStop::new(0.0, with_alpha(glow_color, 0.16 * strength)),
                    GradientStop::new(1.0, with_alpha(glow_color, 0.0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                glow_paint.shader = grad;
                pixmap.fill_path(
                    &path,
                    &glow_paint,
                    FillRule::Winding,
                    tx,
                    clip_mask.as_ref(),
                );
            }
        }
    }

    // 4. Crisp 1px inner rim highlight along wings, side walls, and bottom curve
    if let Some(rim_path) = build_rim_path(geom, 0.5) {
        let mut rim_paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        if let Some((glow_color, strength)) = accent_glow {
            if strength > 0.02 {
                let mix = (strength * 0.45).clamp(0.0, 0.6);
                let r = colors.border.red() * (1.0 - mix) + glow_color.red() * mix;
                let g = colors.border.green() * (1.0 - mix) + glow_color.green() * mix;
                let b = colors.border.blue() * (1.0 - mix) + glow_color.blue() * mix;
                let a = (colors.border.alpha() + 0.16 * strength).min(0.65);
                rim_paint.set_color(Color::from_rgba(r, g, b, a).unwrap_or(colors.border));
            } else {
                rim_paint.set_color(colors.border);
            }
        } else {
            rim_paint.set_color(colors.border);
        }

        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&rim_path, &rim_paint, &stroke, tx, clip_mask.as_ref());
    }

    clip_mask
}

/// Build a rounded rectangle path (for pills, sliders, cards, and active workspace capsules).
pub fn build_rounded_rect(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5).max(0.0));
    let k = 1.0 - 0.552_284_8;

    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    if r > 0.0 {
        pb.cubic_to(x + w - r * k, y, x + w, y + r * k, x + w, y + r);
    }
    pb.line_to(x + w, y + h - r);
    if r > 0.0 {
        pb.cubic_to(x + w, y + h - r * k, x + w - r * k, y + h, x + w - r, y + h);
    }
    pb.line_to(x + r, y + h);
    if r > 0.0 {
        pb.cubic_to(x + r * k, y + h, x, y + h - r * k, x, y + h - r);
    }
    pb.line_to(x, y + r);
    if r > 0.0 {
        pb.cubic_to(x, y + r * k, x + r * k, y, x + r, y);
    }
    pb.close();
    pb.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notch_path_builds_for_compact_and_expanded() {
        let compact = NotchGeometry {
            center_x: 320.0,
            width: 236.0,
            height: 32.0,
            corner_radius: 18.0,
            wing_radius: 14.0,
            scallop: 0.0,
        };
        let path = build_notch_path(&compact).expect("compact path");
        let b = path.bounds();
        assert!(b.top() <= 0.01);
        assert!((b.bottom() - 32.0).abs() < 0.2);

        let expanded = NotchGeometry {
            center_x: 320.0,
            width: 430.0,
            height: 228.0,
            corner_radius: 22.0,
            wing_radius: 14.0,
            scallop: 0.0,
        };
        let path = build_notch_path(&expanded).expect("expanded path");
        let b = path.bounds();
        assert!((b.bottom() - 228.0).abs() < 0.2);
        assert!(b.left() < expanded.left());
        assert!(b.right() > expanded.right());
    }

    #[test]
    fn input_rects_are_strictly_bounded_to_notch() {
        let geom = NotchGeometry {
            center_x: 320.0,
            width: 240.0,
            height: 32.0,
            corner_radius: 16.0,
            wing_radius: 14.0,
            scallop: 0.0,
        };
        let [body, wing] = geom.input_rects();
        assert_eq!(body.x, 200);
        assert_eq!(body.width, 240);
        assert_eq!(body.height, 32);
        assert!(wing.x < body.x);
        assert!(wing.width > body.width);
        assert!(wing.height < body.height);
    }

    #[test]
    fn int_rect_union_and_clamp() {
        let a = IntRect::new(100, 0, 200, 32);
        let b = IntRect::new(150, 0, 300, 120);
        let u = a.union(b);
        assert_eq!(u, IntRect::new(100, 0, 350, 120));
        let c = IntRect::new(-10, -5, 700, 300).clamp(640, 280);
        assert_eq!(c, IntRect::new(0, 0, 640, 280));
    }
}
