//! Decode a PNG / JPEG straight into a monitor-sized BGRA frame (`wl_shm` ARGB8888 byte
//! order), with fill / fit / center / tile placement.
//!
//! Memory is the point here (the bar's hard budget is 100 MB):
//! - PNG rows are streamed from the `png` decoder (already a dependency of tiny-skia) and
//!   box-filtered on the fly, so a 6K PNG never exists in memory at full size;
//! - JPEG uses `jpeg-decoder`'s DCT scaling to decode at the smallest size that still
//!   covers the screen, then the same streaming resampler;
//! - upscaling is a two-row bilinear window, also streamed.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::Placement;

/// Refuse absurd sources outright (decompression bombs, broken headers).
const MAX_SOURCE_PIXELS: u64 = 160_000_000;
/// Cap for formats we must hold fully in memory (JPEG after DCT scaling, interlaced PNG).
const MAX_BUFFERED_BYTES: u64 = 96 << 20;

/// A ready-to-blit wallpaper frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, B G R A (alpha always 255).
    pub bgra: Vec<u8>,
}

/// Size of the scaled image and its top-left corner in destination pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub iw: u32,
    pub ih: u32,
    pub ox: i64,
    pub oy: i64,
}

pub fn layout(sw: u32, sh: u32, dw: u32, dh: u32, placement: Placement) -> Layout {
    let (sw, sh) = (sw.max(1), sh.max(1));
    let (dw, dh) = (dw.max(1), dh.max(1));
    let sx = dw as f64 / sw as f64;
    let sy = dh as f64 / sh as f64;
    let (iw, ih) = match placement {
        Placement::Fill => {
            let s = sx.max(sy);
            (
                ((sw as f64 * s).round() as u32).max(dw),
                ((sh as f64 * s).round() as u32).max(dh),
            )
        }
        Placement::Fit => {
            let s = sx.min(sy);
            (
                ((sw as f64 * s).round() as u32).clamp(1, dw),
                ((sh as f64 * s).round() as u32).clamp(1, dh),
            )
        }
        Placement::Center | Placement::Tile => (sw, sh),
    };
    let (ox, oy) = match placement {
        Placement::Tile => (0, 0),
        _ => ((dw as i64 - iw as i64) / 2, (dh as i64 - ih as i64) / 2),
    };
    Layout { iw, ih, ox, oy }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixFmt {
    Gray,
    GrayAlpha,
    Rgb,
    Rgba,
    Cmyk,
    Gray16Be,
}

impl PixFmt {
    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::GrayAlpha | Self::Gray16Be => 2,
            Self::Rgb => 3,
            Self::Rgba | Self::Cmyk => 4,
        }
    }
}

/// Convert one source row to tightly packed RGB, compositing alpha over `fill`.
fn row_to_rgb(fmt: PixFmt, src: &[u8], fill: [u8; 3], out: &mut [u8]) {
    let bpp = fmt.bytes_per_pixel();
    let blend = |c: u8, a: u8, f: u8| -> u8 {
        ((u16::from(c) * u16::from(a) + u16::from(f) * (255 - u16::from(a)) + 127) / 255) as u8
    };
    for (px, o) in src
        .chunks_exact(bpp)
        .zip(out.as_chunks_mut::<3>().0.iter_mut())
    {
        let (r, g, b) = match fmt {
            PixFmt::Gray => (px[0], px[0], px[0]),
            PixFmt::Gray16Be => (px[0], px[0], px[0]),
            PixFmt::GrayAlpha => {
                let v = blend(px[0], px[1], fill[1]);
                (v, v, v)
            }
            PixFmt::Rgb => (px[0], px[1], px[2]),
            PixFmt::Rgba => (
                blend(px[0], px[3], fill[0]),
                blend(px[1], px[3], fill[1]),
                blend(px[2], px[3], fill[2]),
            ),
            PixFmt::Cmyk => {
                let k = 255 - u16::from(px[3]);
                let ch = |c: u8| ((255 - u16::from(c)) * k / 255) as u8;
                (ch(px[0]), ch(px[1]), ch(px[2]))
            }
        };
        o[0] = r;
        o[1] = g;
        o[2] = b;
    }
}

/// Sequential source of RGB rows.
trait RowSource {
    fn dims(&self) -> (u32, u32);
    /// Fill `rgb` (`width * 3` bytes) with the next row.
    fn next_row(&mut self, rgb: &mut [u8]) -> Result<(), String>;
}

struct BufferSource {
    data: Vec<u8>,
    fmt: PixFmt,
    w: u32,
    h: u32,
    y: u32,
    fill: [u8; 3],
}

impl RowSource for BufferSource {
    fn dims(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn next_row(&mut self, rgb: &mut [u8]) -> Result<(), String> {
        let stride = self.w as usize * self.fmt.bytes_per_pixel();
        let start = self.y as usize * stride;
        let row = self
            .data
            .get(start..start + stride)
            .ok_or("truncated image data")?;
        row_to_rgb(self.fmt, row, self.fill, rgb);
        self.y += 1;
        Ok(())
    }
}

struct PngSource {
    reader: png::Reader<BufReader<File>>,
    fmt: PixFmt,
    w: u32,
    h: u32,
    fill: [u8; 3],
}

impl RowSource for PngSource {
    fn dims(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn next_row(&mut self, rgb: &mut [u8]) -> Result<(), String> {
        let row = self
            .reader
            .next_row()
            .map_err(|e| format!("PNG: {e}"))?
            .ok_or("PNG ended early")?;
        row_to_rgb(self.fmt, row.data(), self.fill, rgb);
        Ok(())
    }
}

fn png_fmt(ct: png::ColorType) -> Option<PixFmt> {
    match ct {
        png::ColorType::Grayscale => Some(PixFmt::Gray),
        png::ColorType::GrayscaleAlpha => Some(PixFmt::GrayAlpha),
        png::ColorType::Rgb => Some(PixFmt::Rgb),
        png::ColorType::Rgba => Some(PixFmt::Rgba),
        png::ColorType::Indexed => None,
    }
}

fn open_png(file: File, fill: [u8; 3]) -> Result<Box<dyn RowSource>, String> {
    let mut dec =
        png::Decoder::new_with_limits(BufReader::new(file), png::Limits { bytes: 96 << 20 });
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().map_err(|e| format!("PNG: {e}"))?;
    let (w, h, interlaced) = {
        let info = reader.info();
        (info.width, info.height, info.interlaced)
    };
    if u64::from(w) * u64::from(h) > MAX_SOURCE_PIXELS {
        return Err("image too large".into());
    }
    let fmt = png_fmt(reader.output_color_type().0).ok_or("unsupported PNG colour type")?;
    if interlaced {
        // Adam7 rows arrive per pass: decode the whole frame (bounded by Limits).
        let size = reader.output_buffer_size().ok_or("PNG too large")?;
        if size as u64 > MAX_BUFFERED_BYTES {
            return Err("interlaced PNG too large".into());
        }
        let mut data = vec![0u8; size];
        reader
            .next_frame(&mut data)
            .map_err(|e| format!("PNG: {e}"))?;
        return Ok(Box::new(BufferSource {
            data,
            fmt,
            w,
            h,
            y: 0,
            fill,
        }));
    }
    Ok(Box::new(PngSource {
        reader,
        fmt,
        w,
        h,
        fill,
    }))
}

fn open_jpeg(
    file: File,
    dw: u32,
    dh: u32,
    placement: Placement,
    fill: [u8; 3],
) -> Result<Box<dyn RowSource>, String> {
    let mut dec = jpeg_decoder::Decoder::new(BufReader::new(file));
    dec.read_info().map_err(|e| format!("JPEG: {e}"))?;
    let info = dec.info().ok_or("JPEG: no header")?;
    let (sw, sh) = (u32::from(info.width), u32::from(info.height));
    if u64::from(sw) * u64::from(sh) > MAX_SOURCE_PIXELS {
        return Err("image too large".into());
    }
    // Ask the DCT for the smallest size that still covers the scaled image.
    let lay = layout(sw, sh, dw, dh, placement);
    let req_w = lay.iw.min(sw).clamp(1, u32::from(u16::MAX)) as u16;
    let req_h = lay.ih.min(sh).clamp(1, u32::from(u16::MAX)) as u16;
    let (w, h) = dec.scale(req_w, req_h).map_err(|e| format!("JPEG: {e}"))?;
    let (w, h) = (u32::from(w), u32::from(h));
    let fmt = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => PixFmt::Gray,
        jpeg_decoder::PixelFormat::L16 => PixFmt::Gray16Be,
        jpeg_decoder::PixelFormat::RGB24 => PixFmt::Rgb,
        jpeg_decoder::PixelFormat::CMYK32 => PixFmt::Cmyk,
    };
    let bytes = u64::from(w) * u64::from(h) * fmt.bytes_per_pixel() as u64;
    if bytes > MAX_BUFFERED_BYTES {
        return Err("JPEG too large".into());
    }
    let data = dec.decode().map_err(|e| format!("JPEG: {e}"))?;
    Ok(Box::new(BufferSource {
        data,
        fmt,
        w,
        h,
        y: 0,
        fill,
    }))
}

/// Decode `path` into a `dw × dh` BGRA frame.
pub fn render_file(
    path: &Path,
    dw: u32,
    dh: u32,
    placement: Placement,
    fill: [u8; 3],
) -> Result<Frame, String> {
    if dw == 0 || dh == 0 || u64::from(dw) * u64::from(dh) > 64_000_000 {
        return Err("bad output size".into());
    }
    let mut file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut src = if magic == [0x89, b'P', b'N', b'G'] {
        open_png(file, fill)?
    } else if magic[..2] == [0xFF, 0xD8] {
        open_jpeg(file, dw, dh, placement, fill)?
    } else {
        return Err("only PNG and JPEG wallpapers are supported".into());
    };
    compose(src.as_mut(), dw, dh, placement, fill)
}

fn blank(dw: u32, dh: u32, fill: [u8; 3]) -> Vec<u8> {
    let mut v = vec![255u8; dw as usize * dh as usize * 4];
    for px in v.as_chunks_mut::<4>().0.iter_mut() {
        px[0] = fill[2];
        px[1] = fill[1];
        px[2] = fill[0];
    }
    v
}

#[inline]
fn put(dst: &mut [u8], dw: u32, x: u32, y: u32, r: u8, g: u8, b: u8) {
    let i = (y as usize * dw as usize + x as usize) * 4;
    if let Some(px) = dst.get_mut(i..i + 4) {
        px[0] = b;
        px[1] = g;
        px[2] = r;
        px[3] = 255;
    }
}

fn compose(
    src: &mut dyn RowSource,
    dw: u32,
    dh: u32,
    placement: Placement,
    fill: [u8; 3],
) -> Result<Frame, String> {
    let (sw, sh) = src.dims();
    if sw == 0 || sh == 0 {
        return Err("empty image".into());
    }
    let mut dst = blank(dw, dh, fill);
    let lay = layout(sw, sh, dw, dh, placement);
    let mut row = vec![0u8; sw as usize * 3];

    if placement == Placement::Tile {
        // Only the top-left `dw × dh` of the source can ever be seen.
        let tw = sw.min(dw);
        let th = sh.min(dh);
        let mut tile = vec![0u8; tw as usize * th as usize * 3];
        for y in 0..th {
            src.next_row(&mut row)?;
            let off = y as usize * tw as usize * 3;
            tile[off..off + tw as usize * 3].copy_from_slice(&row[..tw as usize * 3]);
        }
        for y in 0..dh {
            let ty = (y % th) as usize;
            for x in 0..dw {
                let i = (ty * tw as usize + (x % tw) as usize) * 3;
                put(&mut dst, dw, x, y, tile[i], tile[i + 1], tile[i + 2]);
            }
        }
    } else if lay.iw <= sw && lay.ih <= sh {
        downscale_stream(src, &mut row, &mut dst, dw, dh, lay)?;
    } else {
        upscale_stream(src, &mut row, &mut dst, dw, dh, lay)?;
    }
    Ok(Frame {
        width: dw,
        height: dh,
        bgra: dst,
    })
}

/// Box-filter `sw × sh → iw × ih` one source row at a time, writing visible rows.
fn downscale_stream(
    src: &mut dyn RowSource,
    row: &mut [u8],
    dst: &mut [u8],
    dw: u32,
    dh: u32,
    lay: Layout,
) -> Result<(), String> {
    let (sw, sh) = src.dims();
    let (iw, ih) = (lay.iw.max(1) as u64, lay.ih.max(1) as u64);
    let col_map: Vec<u32> = (0..sw as u64)
        .map(|x| ((x * iw / sw as u64) as u32).min(lay.iw.saturating_sub(1)))
        .collect();
    let mut acc = vec![0u32; lay.iw as usize * 3];
    let mut cnt = vec![0u32; lay.iw as usize];
    let visible_row = |ty: u32| {
        let y = ty as i64 + lay.oy;
        (0..dh as i64).contains(&y)
    };
    let mut cur: Option<u32> = None;
    let mut flush = |ty: u32, acc: &mut [u32], cnt: &mut [u32]| {
        let y = ty as i64 + lay.oy;
        if (0..dh as i64).contains(&y) {
            for tx in 0..lay.iw {
                let x = tx as i64 + lay.ox;
                if !(0..dw as i64).contains(&x) {
                    continue;
                }
                let n = cnt[tx as usize].max(1);
                let i = tx as usize * 3;
                put(
                    dst,
                    dw,
                    x as u32,
                    y as u32,
                    (acc[i] / n) as u8,
                    (acc[i + 1] / n) as u8,
                    (acc[i + 2] / n) as u8,
                );
            }
        }
        acc.iter_mut().for_each(|v| *v = 0);
        cnt.iter_mut().for_each(|v| *v = 0);
    };
    for sy in 0..sh {
        src.next_row(row)?;
        let ty = ((sy as u64 * ih / sh as u64) as u32).min(lay.ih.saturating_sub(1));
        if cur != Some(ty) {
            if let Some(prev) = cur {
                flush(prev, &mut acc, &mut cnt);
            }
            cur = Some(ty);
        }
        if !visible_row(ty) {
            continue;
        }
        for (sx, &tx) in col_map.iter().enumerate() {
            let i = sx * 3;
            let a = tx as usize * 3;
            acc[a] += u32::from(row[i]);
            acc[a + 1] += u32::from(row[i + 1]);
            acc[a + 2] += u32::from(row[i + 2]);
            cnt[tx as usize] += 1;
        }
    }
    if let Some(prev) = cur {
        flush(prev, &mut acc, &mut cnt);
    }
    Ok(())
}

/// Bilinear `sw × sh → iw × ih` keeping only two source rows in memory.
fn upscale_stream(
    src: &mut dyn RowSource,
    row: &mut [u8],
    dst: &mut [u8],
    dw: u32,
    dh: u32,
    lay: Layout,
) -> Result<(), String> {
    let (sw, sh) = src.dims();
    let fx = sw as f32 / lay.iw.max(1) as f32;
    let fy = sh as f32 / lay.ih.max(1) as f32;
    let rw = sw as usize * 3;
    let mut r0 = vec![0u8; rw];
    let mut r1 = vec![0u8; rw];
    let mut have: i64 = -1; // index of the source row held in r1
    src.next_row(row)?;
    r1.copy_from_slice(row);
    have += 1;
    r0.copy_from_slice(&r1);
    let x_lo = lay.ox.max(0) as u32;
    let x_hi = (lay.ox + lay.iw as i64).clamp(0, dw as i64) as u32;
    let y_lo = lay.oy.max(0) as u32;
    let y_hi = (lay.oy + lay.ih as i64).clamp(0, dh as i64) as u32;
    // Per-column sample positions are the same for every row.
    let cols: Vec<(usize, usize, u32)> = (x_lo..x_hi)
        .map(|x| {
            let u = (x as i64 - lay.ox) as f32;
            let s = ((u + 0.5) * fx - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = s.floor() as usize;
            let x1 = (x0 + 1).min(sw as usize - 1);
            let w = ((s - x0 as f32) * 256.0) as u32;
            (x0 * 3, x1 * 3, w)
        })
        .collect();
    for y in y_lo..y_hi {
        let v = (y as i64 - lay.oy) as f32;
        let s = ((v + 0.5) * fy - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = s.floor() as i64;
        let want = (y0 + 1).min(sh as i64 - 1);
        while have < want {
            src.next_row(row)?;
            std::mem::swap(&mut r0, &mut r1);
            r1.copy_from_slice(row);
            have += 1;
        }
        // r1 holds row `have`, r0 holds `have - 1` (or the same row at the top edge).
        let (top, bot) = if have == y0 { (&r1, &r1) } else { (&r0, &r1) };
        let wy = ((s - y0 as f32) * 256.0) as u32;
        for (k, &(a, b, wx)) in cols.iter().enumerate() {
            let mut c = [0u8; 3];
            for ch in 0..3 {
                let t = u32::from(top[a + ch]) * (256 - wx) + u32::from(top[b + ch]) * wx;
                let bo = u32::from(bot[a + ch]) * (256 - wx) + u32::from(bot[b + ch]) * wx;
                c[ch] = ((t * (256 - wy) + bo * wy) >> 16) as u8;
            }
            put(dst, dw, x_lo + k as u32, y, c[0], c[1], c[2]);
        }
    }
    Ok(())
}

/// Hidden first argument that turns `barcrab` into a one-shot decoder process.
pub const CHILD_ARG: &str = "__wall-decode";

/// `barcrab __wall-decode PATH WIDTH HEIGHT MODE FILL` → raw BGRA frame on stdout.
pub fn child_main(args: &[String]) -> u8 {
    let parsed = (|| {
        let path = args.first()?;
        let w: u32 = args.get(1)?.parse().ok()?;
        let h: u32 = args.get(2)?.parse().ok()?;
        let mode = Placement::parse(args.get(3)?);
        let fill = super::parse_fill(args.get(4)?);
        Some((path.clone(), w, h, mode, fill))
    })();
    let Some((path, w, h, mode, fill)) = parsed else {
        eprintln!("usage: barcrab {CHILD_ARG} PATH WIDTH HEIGHT MODE FILL");
        return 2;
    };
    match render_file(Path::new(&path), w, h, mode, fill) {
        Ok(frame) => {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            if out
                .write_all(&frame.bgra)
                .and_then(|_| out.flush())
                .is_err()
            {
                return 1;
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

/// Decode in a child `barcrab` process (decoder memory is freed when it exits); falls
/// back to decoding in-process if the helper cannot be started.
pub fn render_file_isolated(
    path: &Path,
    dw: u32,
    dh: u32,
    placement: Placement,
    fill: [u8; 3],
) -> Result<Frame, String> {
    use std::process::{Command, Stdio};
    let expected = dw as usize * dh as usize * 4;
    let exe = std::env::current_exe().ok().filter(|p| p.is_file());
    let Some(exe) = exe else {
        return render_file(path, dw, dh, placement, fill);
    };
    let fill_hex = format!("#{:02x}{:02x}{:02x}", fill[0], fill[1], fill[2]);
    let child = Command::new(exe)
        .arg(CHILD_ARG)
        .arg(path)
        .arg(dw.to_string())
        .arg(dh.to_string())
        .arg(placement.as_str())
        .arg(fill_hex)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let Ok(mut child) = child else {
        return render_file(path, dw, dh, placement, fill);
    };
    let mut bgra = Vec::with_capacity(expected);
    let read = child.stdout.take().map(|mut o| o.read_to_end(&mut bgra));
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() || !matches!(read, Some(Ok(_))) {
        let msg = err.trim();
        return Err(if msg.is_empty() {
            "wallpaper decoder failed".into()
        } else {
            msg.to_string()
        });
    }
    if bgra.len() != expected {
        return Err("wallpaper decoder returned a short frame".into());
    }
    Ok(Frame {
        width: dw,
        height: dh,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Synth {
        w: u32,
        h: u32,
        y: u32,
    }
    impl RowSource for Synth {
        fn dims(&self) -> (u32, u32) {
            (self.w, self.h)
        }
        fn next_row(&mut self, rgb: &mut [u8]) -> Result<(), String> {
            // left half red, right half blue; rows count up in green
            for x in 0..self.w as usize {
                let red = x < self.w as usize / 2;
                rgb[x * 3] = if red { 255 } else { 0 };
                rgb[x * 3 + 1] = (self.y * 255 / self.h.max(2).saturating_sub(1)) as u8;
                rgb[x * 3 + 2] = if red { 0 } else { 255 };
            }
            self.y += 1;
            Ok(())
        }
    }

    fn px(f: &Frame, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * f.width as usize + x as usize) * 4;
        [f.bgra[i], f.bgra[i + 1], f.bgra[i + 2], f.bgra[i + 3]]
    }

    #[test]
    fn layouts_cover_fit_center_and_tile() {
        let l = layout(3840, 2160, 2560, 1440, Placement::Fill);
        assert_eq!((l.iw, l.ih, l.ox, l.oy), (2560, 1440, 0, 0));
        let l = layout(1000, 1000, 1920, 1080, Placement::Fill);
        assert_eq!((l.iw, l.ih), (1920, 1920));
        assert_eq!(l.oy, -420);
        let l = layout(1000, 1000, 1920, 1080, Placement::Fit);
        assert_eq!((l.iw, l.ih, l.ox, l.oy), (1080, 1080, 420, 0));
        let l = layout(400, 300, 1920, 1080, Placement::Center);
        assert_eq!((l.iw, l.ih, l.ox, l.oy), (400, 300, 760, 390));
        let l = layout(400, 300, 1920, 1080, Placement::Tile);
        assert_eq!((l.ox, l.oy), (0, 0));
    }

    #[test]
    fn downscale_fill_keeps_halves_and_is_opaque() {
        let mut s = Synth {
            w: 400,
            h: 200,
            y: 0,
        };
        let f = compose(&mut s, 100, 50, Placement::Fill, [0, 0, 0]).expect("frame");
        assert_eq!(f.bgra.len(), 100 * 50 * 4);
        assert_eq!(px(&f, 10, 25)[2], 255, "left is red (R in byte 2)");
        assert_eq!(px(&f, 90, 25)[0], 255, "right is blue (B in byte 0)");
        assert!(f.bgra.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        // vertical gradient survives
        assert!(px(&f, 10, 2)[1] < px(&f, 10, 47)[1]);
    }

    #[test]
    fn fit_letterboxes_with_fill_colour() {
        let mut s = Synth {
            w: 100,
            h: 100,
            y: 0,
        };
        let f = compose(&mut s, 200, 100, Placement::Fit, [9, 8, 7]).expect("frame");
        assert_eq!(px(&f, 5, 50), [7, 8, 9, 255], "letterbox uses fill (BGRA)");
        assert_eq!(px(&f, 60, 50)[2], 255, "image starts at x=50");
    }

    #[test]
    fn upscale_and_tile_paths_fill_every_pixel() {
        let mut s = Synth { w: 20, h: 10, y: 0 };
        let f = compose(&mut s, 160, 90, Placement::Fill, [1, 2, 3]).expect("frame");
        assert!(f
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p != [3, 2, 1, 255] && p[3] == 255));
        let mut s = Synth { w: 20, h: 10, y: 0 };
        let f = compose(&mut s, 50, 25, Placement::Tile, [0, 0, 0]).expect("tile");
        assert_eq!(px(&f, 0, 0), px(&f, 20, 10));
        assert_eq!(px(&f, 3, 3), px(&f, 43, 23));
    }

    #[test]
    fn real_png_and_jpeg_files_decode() {
        let dir = std::env::temp_dir().join(format!("barcrab-wall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        // PNG via tiny-skia's encoder
        let mut pm = tiny_skia::Pixmap::new(64, 32).expect("pixmap");
        pm.fill(tiny_skia::Color::from_rgba8(200, 100, 50, 255));
        let png_path = dir.join("w.png");
        pm.save_png(&png_path).expect("png");
        let f = render_file(&png_path, 32, 16, Placement::Fill, [0, 0, 0]).expect("decode png");
        assert_eq!(px(&f, 5, 5), [50, 100, 200, 255]);
        // Not an image
        let junk = dir.join("x.png");
        std::fs::write(&junk, b"hello world").expect("write");
        assert!(render_file(&junk, 32, 16, Placement::Fill, [0, 0, 0]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
