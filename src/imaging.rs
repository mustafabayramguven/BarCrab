//! Small image toolkit: PNG/JPEG decoding into premultiplied RGBA, square cover
//! downscaling, and a from-scratch median-cut palette extractor used for album-art
//! glows and the Chameleon wallpaper theme.

use crate::event::TrayIconRgba;

/// Decoded image in premultiplied RGBA8.
#[derive(Debug, Clone)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Hard cap on encoded input size (protects RAM from huge downloads / files).
pub const MAX_INPUT_BYTES: usize = 24 * 1024 * 1024;

/// Decode PNG or JPEG bytes. JPEGs are decoded at a reduced DCT scale so the
/// longest side is roughly `target_dim` (never a full-size 4K buffer).
pub fn decode(bytes: &[u8], target_dim: u32) -> Option<Rgba> {
    if bytes.len() > MAX_INPUT_BYTES || bytes.len() < 8 {
        return None;
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        let pm = tiny_skia::Pixmap::decode_png(bytes).ok()?;
        return Some(Rgba {
            width: pm.width(),
            height: pm.height(),
            pixels: pm.data().to_vec(),
        });
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return decode_jpeg(bytes, target_dim);
    }
    None
}

fn decode_jpeg(bytes: &[u8], target_dim: u32) -> Option<Rgba> {
    let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(bytes));
    let t = target_dim.clamp(16, 4096) as u16;
    let (w, h) = dec.scale(t, t).ok()?;
    let info = dec.info()?;
    let data = dec.decode().ok()?;
    let (w, h) = (u32::from(w), u32::from(h));
    let n = (w as usize).checked_mul(h as usize)?;
    let mut out = vec![0u8; n.checked_mul(4)?];
    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            if data.len() < n * 3 {
                return None;
            }
            for (i, px) in data.as_chunks::<3>().0.iter().take(n).enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        jpeg_decoder::PixelFormat::L8 => {
            for (i, &l) in data.iter().take(n).enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&[l, l, l, 255]);
            }
        }
        jpeg_decoder::PixelFormat::L16 => {
            for (i, px) in data.as_chunks::<2>().0.iter().take(n).enumerate() {
                let l = px[0];
                out[i * 4..i * 4 + 4].copy_from_slice(&[l, l, l, 255]);
            }
        }
        jpeg_decoder::PixelFormat::CMYK32 => {
            for (i, px) in data.as_chunks::<4>().0.iter().take(n).enumerate() {
                let k = 255 - u16::from(px[3]);
                let c = |v: u8| ((255 - u16::from(v)) * k / 255) as u8;
                out[i * 4..i * 4 + 4].copy_from_slice(&[c(px[0]), c(px[1]), c(px[2]), 255]);
            }
        }
    }
    Some(Rgba {
        width: w,
        height: h,
        pixels: out,
    })
}

/// Center-crop to a square and box-downscale to `size × size` (premultiplied RGBA).
pub fn square_cover(img: &Rgba, size: u32) -> Option<TrayIconRgba> {
    let size = size.clamp(1, 512);
    let side = img.width.min(img.height);
    if side == 0 || img.pixels.len() < (img.width * img.height * 4) as usize {
        return None;
    }
    let ox = (img.width - side) / 2;
    let oy = (img.height - side) / 2;
    let mut out = vec![0u8; (size * size * 4) as usize];
    for dy in 0..size {
        let sy0 = oy + dy * side / size;
        let sy1 = (oy + (dy + 1) * side / size).max(sy0 + 1).min(img.height);
        for dx in 0..size {
            let sx0 = ox + dx * side / size;
            let sx1 = (ox + (dx + 1) * side / size).max(sx0 + 1).min(img.width);
            let mut sum = [0u32; 4];
            let mut cnt = 0u32;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = ((sy * img.width + sx) * 4) as usize;
                    sum[0] += u32::from(img.pixels[i]);
                    sum[1] += u32::from(img.pixels[i + 1]);
                    sum[2] += u32::from(img.pixels[i + 2]);
                    sum[3] += u32::from(img.pixels[i + 3]);
                    cnt += 1;
                }
            }
            let o = ((dy * size + dx) * 4) as usize;
            let c = cnt.max(1);
            for k in 0..4 {
                out[o + k] = (sum[k] / c) as u8;
            }
        }
    }
    Some(TrayIconRgba {
        width: size,
        height: size,
        pixels: out,
    })
}

/// Sample opaque-ish pixels as un-premultiplied RGB (subsampled to ≤ ~6k samples).
fn sample_rgb(pixels: &[u8], width: u32, height: u32) -> Vec<[u8; 3]> {
    let n = (width as usize) * (height as usize);
    let step = (n / 6000).max(1);
    let mut out = Vec::with_capacity(n / step + 1);
    let mut i = 0;
    while i < n {
        let o = i * 4;
        if o + 3 < pixels.len() {
            let a = u16::from(pixels[o + 3]);
            if a >= 128 {
                let un = |v: u8| ((u16::from(v) * 255 + a / 2) / a).min(255) as u8;
                out.push([un(pixels[o]), un(pixels[o + 1]), un(pixels[o + 2])]);
            }
        }
        i += step;
    }
    out
}

/// Classic median-cut quantization: repeatedly split the box with the widest channel
/// range at its median until `k` boxes exist. Returns `(average color, population)`
/// sorted by population (largest first).
pub fn median_cut(samples: &[[u8; 3]], k: usize) -> Vec<([u8; 3], usize)> {
    if samples.is_empty() || k == 0 {
        return Vec::new();
    }
    let mut boxes: Vec<Vec<[u8; 3]>> = vec![samples.to_vec()];
    while boxes.len() < k {
        // Pick the splittable box with the largest channel range (weighted by size)
        let mut best: Option<(usize, usize, u32)> = None;
        for (bi, b) in boxes.iter().enumerate() {
            if b.len() < 2 {
                continue;
            }
            for ch in 0..3 {
                let (mn, mx) = b
                    .iter()
                    .fold((255u8, 0u8), |(lo, hi), p| (lo.min(p[ch]), hi.max(p[ch])));
                let range = u32::from(mx - mn);
                let score = range * (b.len() as u32).clamp(1, 4096).ilog2().max(1);
                if best.is_none_or(|(_, _, s)| score > s) {
                    best = Some((bi, ch, score));
                }
            }
        }
        let Some((bi, ch, score)) = best else {
            break;
        };
        if score == 0 {
            break;
        }
        let mut b = boxes.swap_remove(bi);
        b.sort_unstable_by_key(|p| p[ch]);
        let mid = b.len() / 2;
        let right = b.split_off(mid);
        boxes.push(b);
        boxes.push(right);
    }
    let mut out: Vec<([u8; 3], usize)> = boxes
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| {
            let mut s = [0u64; 3];
            for p in &b {
                for c in 0..3 {
                    s[c] += u64::from(p[c]);
                }
            }
            let n = b.len() as u64;
            (
                [(s[0] / n) as u8, (s[1] / n) as u8, (s[2] / n) as u8],
                b.len(),
            )
        })
        .collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.1));
    out
}

/// HSV saturation & value of an RGB color (`0..1`).
pub fn sat_val(c: [u8; 3]) -> (f32, f32) {
    let mx = f32::from(c[0].max(c[1]).max(c[2])) / 255.0;
    let mn = f32::from(c[0].min(c[1]).min(c[2])) / 255.0;
    let s = if mx <= 0.0 { 0.0 } else { (mx - mn) / mx };
    (s, mx)
}

/// Relative luminance (sRGB, WCAG).
pub fn luminance(c: [u8; 3]) -> f32 {
    let lin = |v: u8| {
        let x = f32::from(v) / 255.0;
        if x <= 0.039_28 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
}

/// WCAG contrast ratio between two colors.
pub fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Lighten a color toward white until it reaches `min_ratio` contrast on `bg`.
pub fn ensure_contrast(mut c: [u8; 3], bg: [u8; 3], min_ratio: f32) -> [u8; 3] {
    for _ in 0..24 {
        if contrast(c, bg) >= min_ratio {
            break;
        }
        for ch in &mut c {
            *ch = (u16::from(*ch) + (255 - u16::from(*ch)) / 6 + 1).min(255) as u8;
        }
    }
    c
}

/// Most characteristic color of an image (used for the album-art ambient glow).
pub fn dominant_color(img: &TrayIconRgba) -> Option<[u8; 3]> {
    let samples = sample_rgb(&img.pixels, img.width, img.height);
    let pal = median_cut(&samples, 6);
    pal.iter()
        .map(|(c, n)| {
            let (s, v) = sat_val(*c);
            // Favor colorful, not-too-dark swatches, still weighted by population.
            let w = (*n as f32).sqrt() * (0.25 + s) * (0.2 + v);
            (w, *c)
        })
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, c)| c)
}

/// `(accent, surface, swatches)` extracted for the Chameleon theme.
pub type ChameleonPalette = ([u8; 3], [u8; 3], Vec<[u8; 3]>);

/// Chameleon theme from a wallpaper: `(accent, surface, swatches)`.
///
/// - `surface` = a very dark, lightly tinted version of the most populous color
/// - `accent` = the most vibrant swatch, lightened until it reaches 4.5:1 on `surface`
pub fn chameleon_palette(img: &Rgba) -> Option<ChameleonPalette> {
    let samples = sample_rgb(&img.pixels, img.width, img.height);
    let pal = median_cut(&samples, 8);
    let (base, _) = *pal.first()?;
    let surface = {
        let mix = |v: u8| ((u16::from(v) * 14) / 100 + 6).min(40) as u8;
        [mix(base[0]), mix(base[1]), mix(base[2])]
    };
    let accent_raw = pal
        .iter()
        .map(|(c, n)| {
            let (s, v) = sat_val(*c);
            let w = (*n as f32).powf(0.35) * (s * 1.6 + 0.1) * (0.35 + v);
            (w, *c)
        })
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, c)| c)?;
    let accent = ensure_contrast(accent_raw, surface, 4.5);
    let mut swatches: Vec<[u8; 3]> = pal.iter().map(|(c, _)| *c).collect();
    swatches.sort_by(|a, b| {
        luminance(*a)
            .partial_cmp(&luminance(*b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    swatches.truncate(5);
    Some((accent, surface, swatches))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgb: [u8; 3]) -> Rgba {
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        Rgba {
            width: w,
            height: h,
            pixels,
        }
    }

    #[test]
    fn median_cut_separates_two_colors() {
        let mut s = vec![[200u8, 40, 30]; 300];
        s.extend(vec![[20u8, 60, 200]; 100]);
        let pal = median_cut(&s, 4);
        assert!(pal.len() >= 2);
        assert_eq!(pal[0].0, [200, 40, 30]);
        assert!(pal.iter().any(|(c, _)| *c == [20, 60, 200]));
        assert!(median_cut(&[], 4).is_empty());
    }

    #[test]
    fn chameleon_accent_has_contrast_and_surface_is_dark() {
        let mut img = solid(40, 40, [30, 60, 40]);
        for px in img.pixels.as_chunks_mut::<4>().0.iter_mut().take(300) {
            *px = [140, 190, 110, 255];
        }
        let (accent, surface, sw) = chameleon_palette(&img).expect("palette");
        assert!(contrast(accent, surface) >= 4.5);
        assert!(luminance(surface) < 0.03);
        assert!(!sw.is_empty());
    }

    #[test]
    fn square_cover_and_bad_input_are_safe() {
        let img = solid(300, 120, [10, 20, 30]);
        let c = square_cover(&img, 64).expect("cover");
        assert_eq!((c.width, c.height), (64, 64));
        assert!(decode(b"not an image at all", 64).is_none());
        assert!(decode(&[0xFF, 0xD8, 0, 0, 0, 0, 0, 0, 0], 64).is_none());
        let broken_png = [0x89, b'P', b'N', b'G', 0, 0, 0, 0, 1, 2, 3];
        assert!(decode(&broken_png, 64).is_none());
    }
}
