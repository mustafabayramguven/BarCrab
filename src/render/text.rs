//! Pure-CPU text shaping & rasterization via `cosmic-text` directly onto `tiny-skia::PixmapMut`.
//!
//! Supports system font fallback, Nerd Fonts, color emoji (`SwashContent::Color`),
//! HiDPI scaling, single-line truncation with ellipsis, and multi-line notification wrapping.

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, Weight, Wrap,
};
use tiny_skia::{Color, Mask, PixmapMut};

/// Styling options for drawing text runs.
#[derive(Debug, Clone, Copy)]
pub struct TextStyle<'a> {
    pub font_family: &'a str,
    pub font_size: f32,
    pub weight: Weight,
    pub color: Color,
    pub max_width: Option<f32>,
    pub max_lines: usize,
}

impl<'a> TextStyle<'a> {
    pub fn regular(font_family: &'a str, font_size: f32, color: Color) -> Self {
        Self {
            font_family,
            font_size,
            weight: Weight::NORMAL,
            color,
            max_width: None,
            max_lines: 1,
        }
    }

    pub fn medium(font_family: &'a str, font_size: f32, color: Color) -> Self {
        Self {
            weight: Weight::MEDIUM,
            ..Self::regular(font_family, font_size, color)
        }
    }

    pub fn semibold(font_family: &'a str, font_size: f32, color: Color) -> Self {
        Self {
            weight: Weight::SEMIBOLD,
            ..Self::regular(font_family, font_size, color)
        }
    }

    pub fn with_max_width(mut self, max_width: f32) -> Self {
        self.max_width = Some(max_width.max(1.0));
        self
    }

    pub fn with_max_lines(mut self, max_lines: usize) -> Self {
        self.max_lines = max_lines.max(1);
        self
    }
}

/// Reusable font system and glyph rasterizer cache.
pub struct TextRenderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

impl TextRenderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
        }
    }

    /// Pick the cleanest installed sans-serif UI font family so large numeric clocks never
    /// fall back to color-emoji keycap bitmaps (e.g. `Noto Color Emoji`).
    pub fn pick_preferred_sans_family(&mut self) -> String {
        const PREFERRED: &[&str] = &[
            "Inter",
            "SF Pro Display",
            "Adwaita Sans",
            "Cantarell",
            "Ubuntu",
            "Noto Sans",
            "Liberation Sans",
            "DejaVu Sans",
            "FreeSans",
        ];
        let db = self.font_system.db();
        for &wanted in PREFERRED {
            let found = db.faces().any(|face| {
                face.families
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(wanted))
            });
            if found {
                return wanted.to_string();
            }
        }
        "sans-serif".to_string()
    }

    fn resolve_family(name: &str) -> Family<'_> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("sans-serif") {
            Family::SansSerif
        } else if trimmed.eq_ignore_ascii_case("serif") {
            Family::Serif
        } else if trimmed.eq_ignore_ascii_case("monospace") {
            Family::Monospace
        } else {
            Family::Name(trimmed)
        }
    }

    /// Measure the logical width (in px) of a single-line string at the given style.
    pub fn measure_width(&mut self, text: &str, style: &TextStyle<'_>) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let metrics = Metrics::new(style.font_size, style.font_size * 1.3);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        let attrs = Attrs::new()
            .family(Self::resolve_family(style.font_family))
            .weight(style.weight);
        {
            let mut b = buffer.borrow_with(&mut self.font_system);
            b.set_wrap(Wrap::None);
            b.set_size(None, Some(metrics.line_height * 2.0));
            b.set_text(text, &attrs, Shaping::Advanced, None);
            b.shape_until_scroll(true);
        }
        buffer.layout_runs().next().map(|r| r.line_w).unwrap_or(0.0)
    }

    /// Truncate `text` with `"…"` so it fits cleanly within `max_width` logical pixels.
    pub fn ellipsize(&mut self, text: &str, style: &TextStyle<'_>, max_width: f32) -> String {
        if text.is_empty() || max_width <= 4.0 {
            return String::new();
        }
        if self.measure_width(text, style) <= max_width {
            return text.to_string();
        }
        let ellipsis = "…";
        let ellipsis_w = self.measure_width(ellipsis, style);
        let budget = (max_width - ellipsis_w).max(0.0);

        let chars: Vec<char> = text.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let candidate: String = chars[..mid].iter().collect();
            if self.measure_width(&candidate, style) <= budget {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let mut out: String = chars[..lo].iter().collect();
        while out.ends_with(char::is_whitespace) {
            out.pop();
        }
        out.push_str(ellipsis);
        out
    }

    /// Draw text with top-left logical position `(x, y)` directly into `pixmap` at HiDPI `scale`,
    /// optionally clipped to `clip` (e.g. the animated notch silhouette mask).
    ///
    /// Returns `(rendered_logical_width, rendered_logical_height)`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        text: &str,
        x: f32,
        y: f32,
        scale: f32,
        style: &TextStyle<'_>,
        clip: Option<&Mask>,
    ) -> (f32, f32) {
        if text.is_empty() || style.color.alpha() <= 0.004 {
            return (0.0, 0.0);
        }

        let display_text = if style.max_lines == 1 {
            if let Some(max_w) = style.max_width {
                self.ellipsize(text, style, max_w)
            } else {
                text.to_string()
            }
        } else {
            text.to_string()
        };

        let scaled_size = (style.font_size * scale).max(6.0);
        let line_height = (scaled_size * 1.32).ceil();
        let metrics = Metrics::new(scaled_size, line_height);

        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        let attrs = Attrs::new()
            .family(Self::resolve_family(style.font_family))
            .weight(style.weight);

        {
            let mut b = buffer.borrow_with(&mut self.font_system);
            b.set_wrap(if style.max_lines > 1 {
                Wrap::WordOrGlyph
            } else {
                Wrap::None
            });
            let max_w_px = style.max_width.map(|w| w * scale);
            let max_h_px = line_height * (style.max_lines as f32) + 2.0;
            b.set_size(max_w_px, Some(max_h_px));
            b.set_text(&display_text, &attrs, Shaping::Advanced, None);
            b.shape_until_scroll(true);
        }

        let origin_x = (x * scale).round() as i32;
        let origin_y = (y * scale).round() as i32;

        let sr = (style.color.red() * 255.0).round() as u32;
        let sg = (style.color.green() * 255.0).round() as u32;
        let sb = (style.color.blue() * 255.0).round() as u32;
        let base_alpha = style.color.alpha().clamp(0.0, 1.0);

        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let clip_data = clip
            .filter(|m| m.width() == pixmap.width() && m.height() == pixmap.height())
            .map(Mask::data);
        let data = pixmap.data_mut();

        let mut max_line_w_px = 0.0_f32;
        let mut lines_drawn = 0usize;

        for (line_idx, run) in buffer.layout_runs().enumerate() {
            if line_idx >= style.max_lines {
                break;
            }
            lines_drawn += 1;
            max_line_w_px = max_line_w_px.max(run.line_w);

            for glyph in run.glyphs.iter() {
                let physical = glyph.physical((0.0, 0.0), 1.0);
                let Some(image) = self
                    .swash_cache
                    .get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };

                let gw = image.placement.width as i32;
                let gh = image.placement.height as i32;
                if gw <= 0 || gh <= 0 {
                    continue;
                }

                let dst_x0 = origin_x + physical.x + image.placement.left;
                let dst_y0 =
                    origin_y + run.line_y.round() as i32 + physical.y - image.placement.top;

                match image.content {
                    SwashContent::Mask => {
                        for gy in 0..gh {
                            let py = dst_y0 + gy;
                            if py < 0 || py >= ph {
                                continue;
                            }
                            let row_off = (py * pw) as usize;
                            let glyph_row = (gy * gw) as usize;
                            for gx in 0..gw {
                                let px = dst_x0 + gx;
                                if px < 0 || px >= pw {
                                    continue;
                                }
                                let cov = image.data[glyph_row + gx as usize];
                                if cov == 0 {
                                    continue;
                                }
                                let pixel_idx = row_off + px as usize;
                                let mask_a = match clip_data {
                                    Some(m) => {
                                        let mc = m[pixel_idx];
                                        if mc == 0 {
                                            continue;
                                        }
                                        mc as f32 / 255.0
                                    }
                                    None => 1.0,
                                };
                                let a = (cov as f32 / 255.0) * base_alpha * mask_a;
                                blend_premul_pixel(&mut data[pixel_idx * 4..][..4], sr, sg, sb, a);
                            }
                        }
                    }
                    SwashContent::Color => {
                        for gy in 0..gh {
                            let py = dst_y0 + gy;
                            if py < 0 || py >= ph {
                                continue;
                            }
                            let row_off = (py * pw) as usize;
                            let glyph_row = (gy * gw) as usize;
                            for gx in 0..gw {
                                let px = dst_x0 + gx;
                                if px < 0 || px >= pw {
                                    continue;
                                }
                                let gidx = (glyph_row + gx as usize) * 4;
                                let cr = image.data[gidx] as u32;
                                let cg = image.data[gidx + 1] as u32;
                                let cb = image.data[gidx + 2] as u32;
                                let ca = image.data[gidx + 3];
                                if ca == 0 {
                                    continue;
                                }
                                let pixel_idx = row_off + px as usize;
                                let mask_a = match clip_data {
                                    Some(m) => {
                                        let mc = m[pixel_idx];
                                        if mc == 0 {
                                            continue;
                                        }
                                        mc as f32 / 255.0
                                    }
                                    None => 1.0,
                                };
                                let a = (ca as f32 / 255.0) * base_alpha * mask_a;
                                blend_premul_pixel(&mut data[pixel_idx * 4..][..4], cr, cg, cb, a);
                            }
                        }
                    }
                    SwashContent::SubpixelMask => {
                        for gy in 0..gh {
                            let py = dst_y0 + gy;
                            if py < 0 || py >= ph {
                                continue;
                            }
                            let row_off = (py * pw) as usize;
                            let glyph_row = (gy * gw) as usize;
                            for gx in 0..gw {
                                let px = dst_x0 + gx;
                                if px < 0 || px >= pw {
                                    continue;
                                }
                                let gidx = (glyph_row + gx as usize) * 4;
                                let cov = ((image.data[gidx] as u16
                                    + image.data[gidx + 1] as u16
                                    + image.data[gidx + 2] as u16)
                                    / 3) as u8;
                                if cov == 0 {
                                    continue;
                                }
                                let pixel_idx = row_off + px as usize;
                                let mask_a = match clip_data {
                                    Some(m) => {
                                        let mc = m[pixel_idx];
                                        if mc == 0 {
                                            continue;
                                        }
                                        mc as f32 / 255.0
                                    }
                                    None => 1.0,
                                };
                                let a = (cov as f32 / 255.0) * base_alpha * mask_a;
                                blend_premul_pixel(&mut data[pixel_idx * 4..][..4], sr, sg, sb, a);
                            }
                        }
                    }
                }
            }
        }

        let logical_w = max_line_w_px / scale;
        let logical_h = (lines_drawn as f32 * line_height) / scale;
        (logical_w, logical_h)
    }

    /// Draw text vertically centered inside `[y, y + box_h]` at logical `x`,
    /// optionally clipped to `clip`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_centered_y(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        text: &str,
        x: f32,
        y: f32,
        box_h: f32,
        scale: f32,
        style: &TextStyle<'_>,
        clip: Option<&Mask>,
    ) -> f32 {
        let line_h = style.font_size * 1.32;
        let top = y + (box_h - line_h) * 0.5;
        let (w, _) = self.draw_text(pixmap, text, x, top, scale, style, clip);
        w
    }
}

impl Default for TextRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Premultiplied Porter-Duff `source-over` onto a `tiny_skia::Pixmap` RGBA pixel.
#[inline(always)]
fn blend_premul_pixel(dst: &mut [u8], sr: u32, sg: u32, sb: u32, a: f32) {
    let inv = 1.0 - a;
    let out_r = (sr as f32 * a + dst[0] as f32 * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    let out_g = (sg as f32 * a + dst[1] as f32 * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    let out_b = (sb as f32 * a + dst[2] as f32 * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    let out_a = (255.0 * a + dst[3] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[0] = out_r;
    dst[1] = out_g;
    dst[2] = out_b;
    dst[3] = out_a;
}
