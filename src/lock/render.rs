//! Pure-CPU 2x HiDPI `tiny-skia` + shared `TextRenderer` lockscreen renderer for `barcrab-lock`.
//!
//! Visual signature:
//! - Velvet obsidian or blurred-screenshot/image backdrop (zero 8-bit gradient banding)
//! - Large Concept B pure-white shadow-cat eyes rendered directly by the shared `crate::eyes` engine
//! - Crisp minimalist clock & date typography rendered via the shared `crate::render::text::TextRenderer`
//! - Frosted obsidian pill password field with glowing focus border, animated dots, Caps Lock pill,
//!   authenticating focus pulse, and damped wrong-password shake + crimson/amber halo
//! - Clean secondary monitor backdrop (with optional minimal clock)

use std::path::Path as FsPath;

use cosmic_text::Weight;
use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap,
    PixmapMut, PixmapPaint, Point, SpreadMode, Stroke, Transform,
};

use crate::config::with_alpha;
use crate::eyes::{crab_eye_reach, draw_crab_eyes};
use crate::lock::config::LockConfig;
use crate::lock::state::{LockEyePhase, LockState, LookSide};
use crate::render::text::{TextRenderer, TextStyle};

/// Pure-CPU lockscreen renderer (reused across all monitor surfaces on the Wayland thread).
pub struct LockRenderer {
    text: TextRenderer,
    sans_family: String,
}

impl LockRenderer {
    pub fn new() -> Self {
        let mut text = TextRenderer::new();
        let sans_family = text.pick_preferred_sans_family();
        Self { text, sans_family }
    }

    /// Render a single monitor frame into `pixmap` (`width * scale` × `height * scale` physical px).
    #[allow(clippy::too_many_arguments)]
    pub fn render_surface(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        logical_w: f32,
        logical_h: f32,
        scale: i32,
        state: &LockState,
        backdrop: Option<&Pixmap>,
        is_primary: bool,
    ) {
        let s = scale.max(1) as f32;
        let ui_alpha = state.springs.ui_opacity.current.clamp(0.0, 1.0);

        // 1. Draw backdrop (pre-blurred image/screenshot OR clean obsidian velvet solid)
        self.draw_backdrop(pixmap, logical_w, logical_h, s, state, backdrop);

        if !is_primary {
            // Secondary monitor: consistent calm dark/blurred backdrop + optional subtle minimal clock
            if state.config.general.show_clock_on_secondary && state.config.clock.enabled {
                let cx = logical_w * 0.5;
                let cy = logical_h * 0.45;
                let col = with_alpha(state.colors.clock, 0.72 * ui_alpha);
                let sz = (state.config.clock.font_size * 0.72).clamp(34.0, 68.0);
                self.draw_text_centered(
                    pixmap,
                    &state.clock_text,
                    cx,
                    cy,
                    sz,
                    Weight::NORMAL,
                    col,
                    s,
                );
                if state.config.date.enabled {
                    let dcol = with_alpha(state.colors.date, 0.62 * ui_alpha);
                    self.draw_text_centered(
                        pixmap,
                        &state.date_text,
                        cx,
                        cy + sz * 0.74,
                        (state.config.date.font_size * 0.90).clamp(13.0, 24.0),
                        Weight::NORMAL,
                        dcol,
                        s,
                    );
                }
            }
            return;
        }

        let cx = logical_w * 0.5;
        let eye_scale = state.springs.eye_scale.current.clamp(0.9, 10.5);
        let eye_cy = (logical_h * state.springs.eye_y_frac.current).max(24.0);

        // 2. Shared Concept D crab eyes, wandering around the lock stage while idle
        if state.config.eyes.enabled {
            let pose = state.to_eye_pose();
            let style = state.eye_style();
            let eye_alpha = if matches!(state.phase, LockEyePhase::UnlockSuccess) {
                // Keep eyes clearly visible as they shrink back toward the top-center notch!
                (1.0 - ((state.phase_elapsed - 0.36) / 0.22).clamp(0.0, 1.0)).clamp(0.15, 1.0)
            } else {
                1.0
            };
            let wander_x = state.springs.wander_x.current.clamp(-1.2, 1.2) * logical_w * 0.30;
            let wander_y = state.springs.wander_y.current.clamp(-1.2, 1.2) * logical_h * 0.05;
            let socket_y = eye_cy + wander_y + crab_eye_reach(eye_scale);
            let _ = draw_crab_eyes(
                pixmap,
                cx + wander_x,
                socket_y,
                eye_scale,
                &pose,
                &style,
                eye_alpha,
                s,
                None,
            );
        }

        if ui_alpha <= 0.02 {
            return;
        }

        // Responsive vertical spacing anchored cleanly across 720p, 1080p, 1440p, and 4K
        let clock_y = (logical_h * 0.535).max(eye_cy + 11.5 * eye_scale + 56.0);
        let mut next_y = clock_y;

        // 3. Crisp minimalist Clock
        if state.config.clock.enabled {
            let clock_sz = (state.config.clock.font_size * (logical_h / 900.0).clamp(0.80, 1.18))
                .clamp(44.0, 112.0);
            let col = with_alpha(state.colors.clock, ui_alpha * 0.97);
            self.draw_text_centered(
                pixmap,
                &state.clock_text,
                cx,
                next_y,
                clock_sz,
                Weight::NORMAL,
                col,
                s,
            );
            next_y += clock_sz * 0.76;
        }

        // 4. Date line
        if state.config.date.enabled {
            let date_sz = (state.config.date.font_size * (logical_h / 900.0).clamp(0.86, 1.12))
                .clamp(14.0, 28.0);
            let col = with_alpha(state.colors.date, ui_alpha * 0.88);
            self.draw_text_centered(
                pixmap,
                &state.date_text,
                cx,
                next_y + 4.0,
                date_sz,
                Weight::NORMAL,
                col,
                s,
            );
            next_y += date_sz + 38.0;
        } else {
            next_y += 26.0;
        }

        // 5. Frosted Obsidian Password Capsule
        let pill_min = logical_h * 0.65;
        let pill_max = (logical_h - 108.0).max(pill_min);
        let pill_y = next_y.clamp(pill_min, pill_max);
        self.draw_password_field(pixmap, cx, pill_y, s, state, ui_alpha);

        // 6. Subtle preview mode footer hint (only shown in `--preview` / `--windowed`)
        if state.preview_mode && !state.preview_hint.is_empty() {
            let hint_col = Color::from_rgba(0.62, 0.64, 0.72, 0.64 * ui_alpha).unwrap();
            self.draw_text_centered(
                pixmap,
                &state.preview_hint,
                cx,
                logical_h - 24.0,
                12.5,
                Weight::NORMAL,
                hint_col,
                s,
            );
        }
    }

    fn draw_backdrop(
        &self,
        pixmap: &mut PixmapMut<'_>,
        logical_w: f32,
        logical_h: f32,
        scale: f32,
        state: &LockState,
        backdrop: Option<&Pixmap>,
    ) {
        let phys_w = pixmap.width() as f32;
        let phys_h = pixmap.height() as f32;

        if let Some(bg_pm) = backdrop {
            let sx = phys_w / (bg_pm.width().max(1) as f32);
            let sy = phys_h / (bg_pm.height().max(1) as f32);
            let paint = PixmapPaint {
                opacity: 1.0,
                blend_mode: tiny_skia::BlendMode::Source,
                quality: FilterQuality::Bilinear,
            };
            pixmap.draw_pixmap(
                0,
                0,
                bg_pm.as_ref(),
                &paint,
                Transform::from_scale(sx, sy),
                None,
            );
        } else {
            // Pure obsidian velvet fill with whisper-subtle vertical tone (zero concentric banding)
            let base = state.colors.background;
            let top = Color::from_rgba(
                (base.red() + 0.012).min(1.0),
                (base.green() + 0.013).min(1.0),
                (base.blue() + 0.020).min(1.0),
                1.0,
            )
            .unwrap_or(base);
            let bot = Color::from_rgba(
                (base.red() * 0.85).max(0.0),
                (base.green() * 0.85).max(0.0),
                (base.blue() * 0.90).max(0.0),
                1.0,
            )
            .unwrap_or(base);
            pixmap.fill(base);

            if let Some(grad) = LinearGradient::new(
                Point::from_xy(0.0, 0.0),
                Point::from_xy(0.0, logical_h),
                vec![GradientStop::new(0.0, top), GradientStop::new(1.0, bot)],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let paint = Paint {
                    shader: grad,
                    anti_alias: false,
                    ..Default::default()
                };
                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, logical_w, logical_h) {
                    pixmap.fill_rect(rect, &paint, Transform::from_scale(scale, scale), None);
                }
            }
        }
    }

    fn draw_password_field(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        cx: f32,
        cy: f32,
        scale: f32,
        state: &LockState,
        ui_alpha: f32,
    ) {
        let cfg = &state.config.input_field;
        let t_scale = Transform::from_scale(scale, scale);

        let w = cfg.width;
        let h = cfg.height;
        let r = cfg.border_radius.min(h * 0.5);
        let shake = state.shake_offset_x();
        let x = cx - w * 0.5 + shake;
        let y = cy - h * 0.5;

        let err_t = state.springs.error_flash.current.clamp(0.0, 1.0);
        let focus_t = state.springs.input_focus.current.clamp(0.0, 1.0);
        let is_auth = matches!(state.phase, LockEyePhase::Authenticating);

        // Soft outer glow on wrong password (warm crimson/amber) or active typing focus
        if err_t > 0.02 {
            let glow_pad = 7.0;
            if let Some(glow_path) = rounded_rect_path(
                x - glow_pad,
                y - glow_pad,
                w + glow_pad * 2.0,
                h + glow_pad * 2.0,
                r + glow_pad,
            ) {
                let mut gp = Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                gp.set_color(with_alpha(
                    state.colors.input_error,
                    0.22 * err_t * ui_alpha,
                ));
                pixmap.fill_path(&glow_path, &gp, FillRule::Winding, t_scale, None);
            }
        } else if focus_t > 0.05 || is_auth {
            let glow_pad = 4.0;
            if let Some(glow_path) = rounded_rect_path(
                x - glow_pad,
                y - glow_pad,
                w + glow_pad * 2.0,
                h + glow_pad * 2.0,
                r + glow_pad,
            ) {
                let pulse = if is_auth {
                    0.55 + 0.45 * (state.phase_elapsed * 6.0).sin().abs()
                } else {
                    1.0
                };
                let mut gp = Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                gp.set_color(with_alpha(
                    state.colors.input_focus_border,
                    0.075 * focus_t.max(0.6) * pulse * ui_alpha,
                ));
                pixmap.fill_path(&glow_path, &gp, FillRule::Winding, t_scale, None);
            }
        }

        // Capsule body fill
        if let Some(pill) = rounded_rect_path(x, y, w, h, r) {
            let bg_col = lerp_color(
                state.colors.input_bg,
                Color::from_rgba(0.22, 0.08, 0.09, state.colors.input_bg.alpha()).unwrap(),
                err_t * 0.45,
            );
            let mut fill_paint = Paint {
                anti_alias: true,
                ..Default::default()
            };
            fill_paint.set_color(with_alpha(bg_col, bg_col.alpha() * ui_alpha));
            pixmap.fill_path(&pill, &fill_paint, FillRule::Winding, t_scale, None);

            // Crisp hairline border (blends idle -> focus -> error crimson/amber)
            let idle_to_focus = lerp_color(
                state.colors.input_border,
                state.colors.input_focus_border,
                focus_t * 0.72,
            );
            let border_col = lerp_color(idle_to_focus, state.colors.input_error, err_t);
            let border_alpha = (0.65 + 0.35 * focus_t.max(err_t)) * ui_alpha;
            let mut stroke_paint = Paint {
                anti_alias: true,
                ..Default::default()
            };
            stroke_paint.set_color(with_alpha(border_col, border_alpha));
            let stroke = Stroke {
                width: if err_t > 0.2 { 1.8 } else { 1.25 },
                ..Default::default()
            };
            pixmap.stroke_path(&pill, &stroke_paint, &stroke, t_scale, None);
        }

        // Authenticating subtle sweeping highlight inside pill
        if is_auth {
            let sweep = ((state.phase_elapsed * 1.45).sin() * 0.5 + 0.5) * (w - 84.0);
            let bx = x + 16.0 + sweep;
            let by = y + h - 4.0;
            if let Some(bar) = rounded_rect_path(bx, by, 52.0, 2.5, 1.25) {
                let mut bp = Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                bp.set_color(with_alpha(state.colors.input_focus_border, 0.80 * ui_alpha));
                pixmap.fill_path(&bar, &bp, FillRule::Winding, t_scale, None);
            }
        }

        // Password dots OR placeholder text
        let count = state.password.char_count();
        if count > 0 {
            let max_visible = ((w - 44.0) / 14.0).floor().max(6.0) as usize;
            let shown = count.min(max_visible);
            let spacing = 13.5_f32;
            let dot_r = 4.2_f32;
            let total_w = (shown.saturating_sub(1) as f32) * spacing;
            let start_x = x + w * 0.5 - total_w * 0.5;
            let dot_col = with_alpha(
                state.colors.input_dot,
                if is_auth {
                    0.65 * ui_alpha
                } else {
                    0.96 * ui_alpha
                },
            );
            let mut dp = Paint {
                anti_alias: true,
                ..Default::default()
            };
            dp.set_color(dot_col);
            for i in 0..shown {
                let dx = start_x + i as f32 * spacing;
                if let Some(dot) = PathBuilder::from_circle(dx, cy, dot_r) {
                    pixmap.fill_path(&dot, &dp, FillRule::Winding, t_scale, None);
                }
            }
        } else if is_auth {
            self.draw_text_centered(
                pixmap,
                "Verifying...",
                x + w * 0.5,
                cy,
                14.5,
                Weight::NORMAL,
                with_alpha(state.colors.placeholder, 0.85 * ui_alpha),
                scale,
            );
        } else {
            self.draw_text_centered(
                pixmap,
                &cfg.placeholder,
                x + w * 0.5,
                cy,
                14.5,
                Weight::NORMAL,
                with_alpha(state.colors.placeholder, 0.72 * ui_alpha),
                scale,
            );
        }

        // Feedback / Caps Lock badges cleanly below the capsule
        let mut meta_y = cy + h * 0.5 + 22.0;
        if let Some(ref msg) = state.status_message {
            let msg_col = with_alpha(state.colors.input_error, 0.95 * ui_alpha);
            self.draw_text_centered(
                pixmap,
                msg,
                cx + shake * 0.35,
                meta_y,
                13.5,
                Weight::NORMAL,
                msg_col,
                scale,
            );
            meta_y += 24.0;
        }

        if cfg.caps_lock_warning && state.caps_lock {
            let pill_w = 118.0;
            let pill_h = 23.0;
            let px = cx - pill_w * 0.5;
            let py = meta_y - pill_h * 0.5;
            if let Some(cap_pill) = rounded_rect_path(px, py, pill_w, pill_h, 11.5) {
                let mut bgp = Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                bgp.set_color(with_alpha(state.colors.caps_warning, 0.14 * ui_alpha));
                pixmap.fill_path(&cap_pill, &bgp, FillRule::Winding, t_scale, None);

                let mut bp = Paint {
                    anti_alias: true,
                    ..Default::default()
                };
                bp.set_color(with_alpha(state.colors.caps_warning, 0.54 * ui_alpha));
                pixmap.stroke_path(
                    &cap_pill,
                    &bp,
                    &Stroke {
                        width: 1.0,
                        ..Default::default()
                    },
                    t_scale,
                    None,
                );
            }
            self.draw_text_centered(
                pixmap,
                "CAPS LOCK ON",
                cx,
                meta_y,
                10.5,
                Weight::BOLD,
                with_alpha(state.colors.caps_warning, 0.95 * ui_alpha),
                scale,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_centered(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        text: &str,
        cx: f32,
        cy: f32,
        font_size: f32,
        weight: Weight,
        color: Color,
        scale: f32,
    ) {
        if text.is_empty() || color.alpha() <= 0.005 {
            return;
        }
        let style = TextStyle {
            font_family: &self.sans_family,
            font_size,
            weight,
            color,
            max_width: None,
            max_lines: 1,
        };
        let w = self.text.measure_width(text, &style);
        let box_h = font_size * 1.32;
        self.text.draw_text_centered_y(
            pixmap,
            text,
            cx - w * 0.5,
            cy - box_h * 0.5,
            box_h,
            scale,
            &style,
            None,
        );
    }
}

impl Default for LockRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert premultiplied RGBA8888 `tiny-skia` pixmap into Wayland `wl_shm::Format::Argb8888`
/// (`[B, G, R, A]` little-endian).
pub fn blit_pixmap_to_argb8888(src: &Pixmap, dst: &mut [u8]) {
    let pixels = src.data();
    let len = pixels.len().min(dst.len());
    for i in (0..len).step_by(4) {
        dst[i] = pixels[i + 2];
        dst[i + 1] = pixels[i + 1];
        dst[i + 2] = pixels[i];
        dst[i + 3] = pixels[i + 3];
    }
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

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Export headless 2x HiDPI PNG previews of every choreography state into `out_dir`.
pub fn export_preview_screenshots(
    cfg: &LockConfig,
    out_dir: &FsPath,
) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "Failed to create preview directory {}: {e}",
            out_dir.display()
        )
    })?;

    let logical_w = 1280u32;
    let logical_h = 720u32;
    let scale = 2i32;

    let mut renderer = LockRenderer::new();
    let mut state = LockState::new(cfg.clone(), false, None);
    state.clock_text = "22:48".into();
    state.date_text = "Monday, 30 November".into();

    let scenes: [(&str, LockEyePhase, usize, bool); 5] = [
        ("barcrab_lock_1_idle.png", LockEyePhase::Idle, 0, false),
        (
            "barcrab_lock_2_typing_look_away.png",
            LockEyePhase::TypingLookAway {
                side: LookSide::Right,
            },
            6,
            false,
        ),
        (
            "barcrab_lock_3_sneaky_peek.png",
            LockEyePhase::SneakyPeek {
                side: LookSide::Right,
            },
            6,
            false,
        ),
        (
            "barcrab_lock_4_wrong_password.png",
            LockEyePhase::WrongPassword,
            0,
            true,
        ),
        (
            "barcrab_lock_5_unlock_success.png",
            LockEyePhase::UnlockSuccess,
            0,
            false,
        ),
    ];

    let mut saved = Vec::new();
    for (filename, phase, dots, caps) in scenes {
        state.caps_lock = caps;
        state.snap_to_phase_for_preview(phase, dots);
        let mut pm = Pixmap::new(logical_w * scale as u32, logical_h * scale as u32)
            .ok_or_else(|| "Failed to allocate preview Pixmap".to_string())?;
        renderer.render_surface(
            &mut pm.as_mut(),
            logical_w as f32,
            logical_h as f32,
            scale,
            &state,
            None,
            true,
        );
        let target = out_dir.join(filename);
        pm.save_png(&target)
            .map_err(|e| format!("Failed to save {}: {e}", target.display()))?;
        saved.push(target.display().to_string());
    }
    Ok(saved)
}
