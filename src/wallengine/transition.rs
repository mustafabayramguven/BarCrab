//! In-place wallpaper transitions on the shm buffer.
//!
//! The old wallpaper is never kept: each step only rewrites the pixels that change
//! between progress `prev` and `now`, reading from the new frame (`target`).
//! - Grow: an expanding circle from under the notch (only the new ring is copied)
//! - Wipe: a left-to-right band
//! - Fade: an incremental cross-fade, `d += (t - d) · (e₁ - e₀) / (1 - e₀)`, which
//!   lands exactly on `lerp(old, new, e₁)` without storing `old`; the last step copies
//! - None: one copy

use super::TransitionKind;

/// Damage rectangle in buffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Damage {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Eased progress for `kind` (`t` in 0..=1).
pub fn ease(kind: TransitionKind, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match kind {
        TransitionKind::Grow | TransitionKind::Wipe => {
            if t < 0.5 {
                4.0 * t * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
            }
        }
        TransitionKind::Fade => t * t * (3.0 - 2.0 * t),
        TransitionKind::None => 1.0,
    }
}

fn copy_span(dst: &mut [u8], target: &[u8], w: u32, y: u32, x0: u32, x1: u32) {
    if x1 <= x0 {
        return;
    }
    let row = y as usize * w as usize * 4;
    let (a, b) = (row + x0 as usize * 4, row + x1 as usize * 4);
    if let (Some(d), Some(t)) = (dst.get_mut(a..b), target.get(a..b)) {
        d.copy_from_slice(t);
    }
}

fn full(w: u32, h: u32) -> Damage {
    Damage {
        x: 0,
        y: 0,
        w: w as i32,
        h: h as i32,
    }
}

/// Advance from `prev` to `now` (raw progress, 0..=1). Returns the area that changed.
#[allow(clippy::too_many_arguments)]
pub fn step(
    kind: TransitionKind,
    dst: &mut [u8],
    target: &[u8],
    w: u32,
    h: u32,
    origin: (f32, f32),
    prev: f32,
    now: f32,
) -> Option<Damage> {
    let len = w as usize * h as usize * 4;
    if w == 0 || h == 0 || dst.len() < len || target.len() < len || now <= prev {
        return None;
    }
    let done = now >= 1.0;
    if kind == TransitionKind::None || (done && kind == TransitionKind::Fade) {
        dst[..len].copy_from_slice(&target[..len]);
        return Some(full(w, h));
    }
    let (e0, e1) = (ease(kind, prev), if done { 1.0 } else { ease(kind, now) });
    match kind {
        TransitionKind::Fade => {
            if e1 <= e0 {
                return None;
            }
            let f = (((e1 - e0) / (1.0 - e0).max(1e-4)) * 256.0).round() as i32;
            let f = f.clamp(0, 256);
            for (d, t) in dst[..len]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(target[..len].as_chunks::<4>().0.iter())
            {
                for c in 0..3 {
                    let dv = i32::from(d[c]);
                    d[c] = (dv + ((i32::from(t[c]) - dv) * f) / 256) as u8;
                }
            }
            Some(full(w, h))
        }
        TransitionKind::Wipe => {
            let x0 = (e0 * w as f32).floor().clamp(0.0, w as f32) as u32;
            let x1 = if done {
                w
            } else {
                (e1 * w as f32).ceil().clamp(0.0, w as f32) as u32
            };
            if x1 <= x0 {
                return None;
            }
            for y in 0..h {
                copy_span(dst, target, w, y, x0, x1);
            }
            Some(Damage {
                x: x0 as i32,
                y: 0,
                w: (x1 - x0) as i32,
                h: h as i32,
            })
        }
        TransitionKind::Grow => {
            let (ox, oy) = origin;
            let corner = |cx: f32, cy: f32| ((cx - ox).powi(2) + (cy - oy).powi(2)).sqrt();
            let reach = corner(0.0, 0.0)
                .max(corner(w as f32, 0.0))
                .max(corner(0.0, h as f32))
                .max(corner(w as f32, h as f32))
                + 2.0;
            let r0 = e0 * reach;
            let r1 = if done { reach + 2.0 } else { e1 * reach };
            if r1 <= r0 {
                return None;
            }
            let span = |r: f32, dy: f32| -> Option<(u32, u32)> {
                let q = r * r - dy * dy;
                if q <= 0.0 {
                    return None;
                }
                let half = q.sqrt();
                let a = (ox - half).floor().clamp(0.0, w as f32) as u32;
                let b = (ox + half).ceil().clamp(0.0, w as f32) as u32;
                (b > a).then_some((a, b))
            };
            let y_lo = (oy - r1).floor().clamp(0.0, h as f32) as u32;
            let y_hi = (oy + r1).ceil().clamp(0.0, h as f32) as u32;
            for y in y_lo..y_hi {
                let dy = y as f32 + 0.5 - oy;
                let Some((a1, b1)) = span(r1, dy) else {
                    continue;
                };
                match span(r0, dy) {
                    Some((a0, b0)) => {
                        copy_span(dst, target, w, y, a1, a0.max(a1));
                        copy_span(dst, target, w, y, b0.min(b1), b1);
                    }
                    None => copy_span(dst, target, w, y, a1, b1),
                }
            }
            let x_lo = (ox - r1).floor().clamp(0.0, w as f32) as i32;
            let x_hi = (ox + r1).ceil().clamp(0.0, w as f32) as i32;
            Some(Damage {
                x: x_lo,
                y: y_lo as i32,
                w: (x_hi - x_lo).max(0),
                h: (y_hi - y_lo) as i32,
            })
        }
        TransitionKind::None => Some(full(w, h)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(w: u32, h: u32) -> (Vec<u8>, Vec<u8>) {
        let old = vec![10u8; (w * h * 4) as usize];
        let mut new = vec![200u8; (w * h * 4) as usize];
        for (i, b) in new.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        (old, new)
    }

    fn run(kind: TransitionKind, steps: u32) -> (Vec<u8>, Vec<u8>) {
        let (w, h) = (64u32, 36u32);
        let (mut dst, target) = frames(w, h);
        let mut prev = 0.0;
        for i in 1..=steps {
            let now = i as f32 / steps as f32;
            step(kind, &mut dst, &target, w, h, (32.0, 0.0), prev, now);
            prev = now;
        }
        (dst, target)
    }

    #[test]
    fn every_transition_lands_exactly_on_the_new_frame() {
        for kind in [
            TransitionKind::Grow,
            TransitionKind::Fade,
            TransitionKind::Wipe,
            TransitionKind::None,
        ] {
            for steps in [1, 7, 60] {
                let (dst, target) = run(kind, steps);
                assert_eq!(dst, target, "{kind:?} with {steps} steps");
            }
        }
    }

    #[test]
    fn grow_reveals_from_the_origin_first() {
        let (w, h) = (64u32, 36u32);
        let (mut dst, target) = frames(w, h);
        let dmg = step(
            TransitionKind::Grow,
            &mut dst,
            &target,
            w,
            h,
            (32.0, 0.0),
            0.0,
            0.3,
        )
        .expect("damage");
        assert!(
            dmg.w < w as i32 && dmg.h < h as i32,
            "partial damage {dmg:?}"
        );
        let at = |x: u32, y: u32| ((y * w + x) * 4) as usize;
        assert_eq!(dst[at(32, 1)], target[at(32, 1)], "near the notch revealed");
        assert_eq!(dst[at(0, 35)], 10, "far corner still old");
    }

    #[test]
    fn fade_midpoint_is_between_old_and_new() {
        let (w, h) = (8u32, 8u32);
        let mut dst = vec![0u8; (w * h * 4) as usize];
        let target = vec![200u8; (w * h * 4) as usize];
        step(
            TransitionKind::Fade,
            &mut dst,
            &target,
            w,
            h,
            (0.0, 0.0),
            0.0,
            0.5,
        );
        assert!((90..=110).contains(&dst[0]), "got {}", dst[0]);
        assert!(step(
            TransitionKind::Fade,
            &mut dst,
            &target,
            w,
            h,
            (0.0, 0.0),
            0.5,
            0.5
        )
        .is_none());
    }
}
