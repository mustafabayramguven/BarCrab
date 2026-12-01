//! Pure-CPU frame composer using `tiny-skia` + `cosmic-text` with damage tracking,
//! unified minimalist monochrome styling, and direct RGBA -> `wl_shm` ARGB8888 blitting.

pub mod crab;
pub mod launcher;
pub mod notch;
pub mod text;
pub mod traymenu;
pub mod widgets;

use tiny_skia::{Color, Mask, Pixmap, PixmapPaint};

use crate::config::with_alpha;
use crate::event::NotificationUrgency;
use crate::eyes::{draw_crab_eyes, EyePose, EyeStyle};
use crate::render::crab::{draw_crab_arm, CrabArm};
use crate::render::notch::{paint_notch_shell, IntRect, NotchGeometry};
use crate::render::text::{TextRenderer, TextStyle};
use crate::render::widgets::{
    draw_discrete_blocks, draw_equalizer, draw_icon_battery, draw_icon_kbd_light, draw_icon_mic,
    draw_icon_monitor, draw_icon_moon, draw_icon_speaker, draw_icon_sun, draw_icon_wifi,
    draw_rgba_rounded, draw_slider, draw_tray_icon_rgba, fill_circle, fill_rounded_rect,
    meter_load_color,
};
use crate::state::{HitAction, HitRegion, NotchMode, NotchState, OsdKind, RectF};

/// Anchor of the persistent Concept D crab eyes within a given mode.
///
/// `socket_y` is the shell edge the eye sockets sit on; `flip` is `0.0` when the
/// eyes hang below it (compact / OSD) and `1.0` when they stand above it (tall headers).
#[derive(Debug, Clone, Copy)]
struct EyeAnchor {
    cx: f32,
    socket_y: f32,
    eye_scale: f32,
    curious_floor: f32,
    flip: f32,
}

/// Owns the persistent `tiny-skia` offscreen canvas, text shaper, and damage rect history.
pub struct Renderer {
    pixmap: Pixmap,
    text: TextRenderer,
    last_painted_rect: Option<IntRect>,
    /// Lazily decoded freedesktop app icons for Spotlight rows.
    pub app_icons: launcher::AppIconCache,
    /// Slint Hub layer (`None` if Slint could not be initialised in this thread).
    pub hub: Option<crate::ui::HubHost>,
    /// Extra Hub data supplied by the app (wallpaper thumbnails, version).
    pub hub_inputs: crate::ui::HubInputs,
}

impl Renderer {
    pub fn new(width: u32, height: u32) -> Self {
        let pixmap = Pixmap::new(width.max(1), height.max(1)).expect("allocate render pixmap");
        Self {
            pixmap,
            text: TextRenderer::new(),
            last_painted_rect: None,
            app_icons: launcher::AppIconCache::default(),
            hub: crate::ui::HubHost::new(),
            hub_inputs: crate::ui::HubInputs {
                thumbs: Vec::new(),
                version: env!("CARGO_PKG_VERSION"),
            },
        }
    }

    /// Resize the offscreen canvas when scale factor or canvas dimensions change.
    pub fn ensure_size(&mut self, width: u32, height: u32) -> bool {
        let w = width.max(1);
        let h = height.max(1);
        if self.pixmap.width() == w && self.pixmap.height() == h {
            return false;
        }
        self.pixmap = Pixmap::new(w, h).expect("resize render pixmap");
        self.last_painted_rect = None;
        true
    }

    /// Render the current `NotchState` frame into the offscreen pixmap.
    ///
    /// Returns `(damage_rect, blit_rect)` in physical buffer pixels.
    pub fn render(&mut self, state: &mut NotchState, scale: i32) -> (IntRect, IntRect) {
        let scale = scale.max(1);
        let buf_w = state.canvas_width * scale as u32;
        let buf_h = state.canvas_height * scale as u32;
        let resized = self.ensure_size(buf_w, buf_h);

        let bw = self.pixmap.width() as i32;
        let bh = self.pixmap.height() as i32;
        let scale_f = scale as f32;

        // Always clear the entire offscreen canvas to transparent so no glyph or
        // shadow pixel can ever linger outside the shrinking notch silhouette.
        self.pixmap.data_mut().fill(0);

        let geom = state.current_geometry();
        let current_rect = geom.logical_paint_bounds().scale(scale).clamp(bw, bh);
        let accent_glow = resolve_shell_glow(state);

        let clip_mask = {
            let mut pm = self.pixmap.as_mut();
            paint_notch_shell(&mut pm, &geom, &state.colors, scale_f, accent_glow)
        };

        state.hit_regions.clear();

        let compact_alpha = state.springs.compact_opacity.unit_clamped();
        let hub_alpha = state.springs.hub_opacity.unit_clamped();
        let notif_alpha = state.springs.notif_opacity.unit_clamped();
        let osd_alpha = state.springs.osd_opacity.unit_clamped();

        let compact_eye_anchor = if compact_alpha > 0.015 {
            self.render_compact(
                state,
                &geom,
                compact_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::Idle),
            )
        } else {
            None
        };
        state.appendage_rects.clear();
        let hub_eye_anchor = if hub_alpha > 0.015 {
            self.render_hub(state, &geom, hub_alpha, scale_f, clip_mask.as_ref())
        } else {
            state.hub_animating = false;
            None
        };
        let notif_eye_anchor = if notif_alpha > 0.015 {
            self.render_notification(
                state,
                &geom,
                notif_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::Notification),
            )
        } else {
            None
        };
        let osd_eye_anchor = if osd_alpha > 0.015 {
            self.render_osd(state, &geom, osd_alpha, scale_f, clip_mask.as_ref())
        } else {
            None
        };
        let launcher_alpha = state.springs.launcher_opacity.unit_clamped();
        let launcher_eye_anchor = if launcher_alpha > 0.015 {
            self.render_launcher(
                state,
                &geom,
                launcher_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::Launcher),
            )
        } else {
            None
        };

        let traymenu_alpha = state.springs.traymenu_opacity.unit_clamped();
        let traymenu_eye_anchor = if traymenu_alpha > 0.015 {
            self.render_tray_menu(
                state,
                &geom,
                traymenu_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::TrayMenu),
            )
        } else {
            None
        };

        // Far-left RAM / far-right CPU crab arms hanging from the shell's lower corners
        // (compact mode only; they fold away with the compact layer's opacity).
        if compact_alpha > 0.015 && state.config.modules.telemetry && geom.width >= 150.0 {
            self.render_crab_arms(state, &geom, compact_alpha, scale_f);
        }

        // Dodge auto-return countdown: a faint hairline along the notch's bottom lip
        // that shrinks toward the center while the notch waits to slide home.
        if compact_alpha > 0.015 {
            if let Some(left) = state.dodge_return_remaining(std::time::Instant::now()) {
                let span = (geom.width - geom.corner_radius * 2.0 - 8.0).max(0.0) * left;
                if span > 1.0 {
                    let mut pm = self.pixmap.as_mut();
                    fill_rounded_rect(
                        &mut pm,
                        geom.center_x - span * 0.5,
                        geom.height - 3.5,
                        span,
                        1.5,
                        0.75,
                        with_alpha(state.colors.text_secondary, 0.55 * compact_alpha),
                        scale_f,
                        clip_mask.as_ref(),
                    );
                }
            }
        }

        // Persistent Concept D crab eyes interpolated smoothly across ALL modes
        // (Idle, ExpandedHub, Notification, TransientOsd, Launcher) so they never vanish.
        if state.config.companion.enabled {
            let mut sum_w = 0.0_f32;
            let mut sum_x = 0.0_f32;
            let mut sum_y = 0.0_f32;
            let mut sum_s = 0.0_f32;
            let mut sum_curious = 0.0_f32;
            let mut sum_flip = 0.0_f32;

            for (w, anchor) in [
                (compact_alpha, compact_eye_anchor),
                (hub_alpha, hub_eye_anchor),
                (notif_alpha, notif_eye_anchor),
                (osd_alpha, osd_eye_anchor),
                (launcher_alpha, launcher_eye_anchor),
                (traymenu_alpha, traymenu_eye_anchor),
            ] {
                if w > 0.005 {
                    if let Some(a) = anchor {
                        sum_w += w;
                        sum_x += a.cx * w;
                        sum_y += a.socket_y * w;
                        sum_s += a.eye_scale * w;
                        sum_curious += a.curious_floor * w;
                        sum_flip += a.flip * w;
                    }
                }
            }

            if sum_w > 0.005 {
                let eyes_cx = sum_x / sum_w;
                let socket_y = sum_y / sum_w;
                let eye_scale = sum_s / sum_w;
                let curious_floor = sum_curious / sum_w;
                let flip = (sum_flip / sum_w).clamp(0.0, 1.0);
                let eye_alpha = sum_w.clamp(0.0, 1.0);
                let look_x = state.effective_eye_look_x();
                // Hanging eyes look slightly down at the desktop; standing eyes glance
                // down toward an incoming notification message.
                let raw_look_y = state.springs.eye_look_y.current * 2.0 - 0.6;
                let look_y = (raw_look_y * (1.0 - notif_alpha * 0.45) + 0.85 * notif_alpha * 0.45)
                    .clamp(-1.0, 1.0);
                let mood = state.eye_mood();
                let pose = EyePose {
                    look_x: mood.look_x_override.unwrap_or(look_x),
                    look_y: mood.look_y_override.unwrap_or(look_y),
                    blink: state.blink_amount(),
                    sleepy: state.springs.eye_sleepy.unit_clamped(),
                    curious: state.springs.eye_curious.unit_clamped().max(curious_floor),
                    suspicious: 0.0,
                    happy: mood.happy,
                    head_tilt_deg: -6.0 * state.springs.eye_curious.unit_clamped() + mood.tilt_deg,
                    pupil_scale: mood.pupil_scale,
                    breath_scale: 1.0,
                    flip,
                    stalk_extend: mood.stalk_extend,
                    worried: mood.worried,
                    splay_deg: mood.splay_deg,
                };
                let style = EyeStyle {
                    socket_fill: Some(state.colors.background_bottom),
                    socket_rim: state.colors.border,
                    ..EyeStyle::default()
                };

                let mut pm = self.pixmap.as_mut();
                let bounds = draw_crab_eyes(
                    &mut pm,
                    eyes_cx,
                    socket_y,
                    eye_scale,
                    &pose,
                    &style,
                    eye_alpha,
                    scale_f,
                    clip_mask.as_ref(),
                );

                if let Some(b) = bounds {
                    let rect = RectF::new(b.x0, b.y0.max(0.0), b.width(), b.height());
                    state.appendage_rects.push(rect);
                    if matches!(state.mode, NotchMode::Idle | NotchMode::ExpandedHub) {
                        state.hit_regions.push(HitRegion {
                            rect,
                            action: HitAction::PokeCompanion,
                        });
                    }
                }
            }
        }

        // Appendages (hanging eyes & arms) extend below the shell: include them in damage.
        let mut current_rect = current_rect;
        for r in &state.appendage_rects {
            let ir = IntRect::new(
                r.x.floor() as i32 - 2,
                r.y.floor() as i32 - 2,
                r.w.ceil() as i32 + 4,
                r.h.ceil() as i32 + 4,
            )
            .scale(scale)
            .clamp(bw, bh);
            current_rect = current_rect.union(ir);
        }

        let full_rect = IntRect::new(0, 0, bw, bh);
        // The Hub layer (arms, legs, pills) spans the whole canvas.
        if hub_alpha > 0.005 {
            current_rect = full_rect;
        }
        let damage_rect = if resized {
            full_rect
        } else {
            self.last_painted_rect
                .map_or(full_rect, |prev| prev.union(current_rect))
                .clamp(bw, bh)
        };

        // Always blit the entire clean canvas into the wl_shm SlotPool buffer so
        // triple/multi-buffered slots reused from earlier expanded frames never leak
        // stale pixels outside the current notch silhouette.
        let blit_rect = full_rect;
        self.last_painted_rect = Some(current_rect);

        (damage_rect, blit_rect)
    }

    /// Copy `region` from the internal RGBA premultiplied `Pixmap` into a `wl_shm::Format::Argb8888`
    /// little-endian (`[B, G, R, A]`) buffer slice.
    pub fn blit_to_argb8888(&self, dst: &mut [u8], region: IntRect) {
        let bw = self.pixmap.width() as i32;
        let bh = self.pixmap.height() as i32;
        let r = region.clamp(bw, bh);
        if r.is_empty() {
            return;
        }

        let src = self.pixmap.data();
        let stride = (bw as usize) * 4;

        for y in r.y..(r.y + r.height) {
            let row_start = (y as usize) * stride + (r.x as usize) * 4;
            let row_len = (r.width as usize) * 4;
            let srow = &src[row_start..row_start + row_len];
            let drow = &mut dst[row_start..row_start + row_len];

            let (s_pixels, _) = srow.as_chunks::<4>();
            let (d_pixels, _) = drow.as_chunks_mut::<4>();
            for (sp, dp) in s_pixels.iter().zip(d_pixels.iter_mut()) {
                dp[0] = sp[2]; // B
                dp[1] = sp[1]; // G
                dp[2] = sp[0]; // R
                dp[3] = sp[3]; // A
            }
        }
    }

    /// Render the Idle / Compact top-center pill (restrained, balanced, zero clutter).
    fn render_compact(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) -> Option<EyeAnchor> {
        let mut pm = self.pixmap.as_mut();
        let slide_y = (1.0 - alpha) * -4.0;
        let cy = geom.height * 0.5 + slide_y;

        // 0. RAM / CPU now live in the hanging crab arms (see `render_crab_arms`); keep a
        //    slightly wider inner padding so content never crowds the shoulder joints.
        let pad_x = if state.config.modules.telemetry && geom.width >= 150.0 {
            18.0
        } else {
            14.0
        };

        let left = geom.left() + pad_x;
        let right = geom.right() - pad_x;

        // 1. Left side: Workspace indicators (crisp active capsule + subtle inactive dots)
        let mut cursor_x = left;
        if state.config.modules.workspaces {
            if state.workspaces.is_empty() {
                fill_circle(
                    &mut pm,
                    cursor_x + 4.0,
                    cy,
                    3.0,
                    with_alpha(state.colors.accent, 0.85 * alpha),
                    scale,
                    clip,
                );
                cursor_x += 14.0;
            } else {
                for ws in state.workspaces.iter().take(8) {
                    let pill_w = if ws.active { 18.0 } else { 6.5 };
                    let pill_h = 6.5;
                    let col = if ws.active {
                        with_alpha(state.colors.accent, alpha)
                    } else if ws.urgent {
                        with_alpha(state.colors.urgency_critical, alpha)
                    } else if ws.occupied {
                        with_alpha(state.colors.text_secondary, 0.65 * alpha)
                    } else {
                        with_alpha(state.colors.text_secondary, 0.28 * alpha)
                    };
                    fill_rounded_rect(
                        &mut pm,
                        cursor_x,
                        cy - pill_h * 0.5,
                        pill_w,
                        pill_h,
                        pill_h * 0.5,
                        col,
                        scale,
                        clip,
                    );
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(cursor_x - 3.0, 0.0, pill_w + 6.0, geom.height),
                            action: HitAction::Workspace(ws.id),
                        });
                    }
                    cursor_x += pill_w + 5.0;
                }
            }
        }

        // 1b. Live Pomodoro / countdown pill (ring + MM:SS)
        if let Some(ref timer) = state.timer {
            let label = timer.label();
            let st = TextStyle::semibold(
                &state.config.appearance.font_family,
                10.5,
                with_alpha(state.colors.text_primary, alpha),
            );
            let tw = self.text.measure_width(&label, &st);
            let pill_w = tw + 30.0;
            let px = cursor_x + 2.0;
            fill_rounded_rect(
                &mut pm,
                px,
                cy - 9.0,
                pill_w,
                18.0,
                9.0,
                with_alpha(Color::WHITE, 0.09 * alpha),
                scale,
                clip,
            );
            let ring_c = (px + 11.0, cy);
            let frac = timer.fraction_left();
            crate::render::crab::draw_ring(
                &mut pm,
                ring_c,
                5.0,
                frac,
                with_alpha(Color::WHITE, 0.18 * alpha),
                with_alpha(
                    if timer.kind == crate::state::TimerKind::Break {
                        state.colors.accent_secondary
                    } else {
                        state.colors.accent
                    },
                    alpha,
                ),
                scale,
                clip,
            );
            self.text.draw_text_centered_y(
                &mut pm,
                &label,
                px + 21.0,
                cy - 9.0,
                18.0,
                scale,
                &st,
                clip,
            );
            cursor_x = px + pill_w + 6.0;
        }

        // 1c. Now playing: tiny cover + title while music plays (compact morph)
        if state.config.tools.now_playing_morph
            && state.config.modules.media
            && state.media.active
            && state.media.playing
        {
            let max_text = 118.0;
            let mut tx = cursor_x + 4.0;
            if let Some(ref art) = state.album_art {
                draw_rgba_rounded(
                    &mut pm,
                    &art.image,
                    tx,
                    cy - 10.0,
                    20.0,
                    5.5,
                    alpha,
                    scale,
                    clip,
                );
                tx += 26.0;
            }
            let title = if state.media.title.is_empty() {
                state.media.player_name.clone()
            } else {
                state.media.title.clone()
            };
            let st = TextStyle::semibold(
                &state.config.appearance.font_family,
                10.0,
                with_alpha(state.colors.text_primary, alpha),
            )
            .with_max_width(max_text);
            self.text
                .draw_text(&mut pm, &title, tx, cy - 13.0, scale, &st, clip);
            if !state.media.artist.is_empty() {
                let st2 = TextStyle::regular(
                    &state.config.appearance.font_family,
                    8.5,
                    with_alpha(state.colors.text_secondary, alpha),
                )
                .with_max_width(max_text);
                self.text.draw_text(
                    &mut pm,
                    &state.media.artist,
                    tx,
                    cy + 0.5,
                    scale,
                    &st2,
                    clip,
                );
            }
            cursor_x = tx + max_text + 4.0;
        }

        // 2. Right side: Clock + contextual status pills (strictly when relevant)
        let mut right_x = right;

        if state.config.modules.clock {
            let style = TextStyle::semibold(
                &state.config.appearance.font_family,
                state.config.appearance.font_size,
                with_alpha(state.colors.text_primary, alpha),
            );
            let clock_w = self.text.measure_width(&state.clock_text, &style);
            let clock_x = (right_x - clock_w).max(cursor_x + 6.0);
            self.text.draw_text_centered_y(
                &mut pm,
                &state.clock_text,
                clock_x,
                slide_y,
                geom.height,
                scale,
                &style,
                clip,
            );
            right_x = clock_x - 10.0;
        }

        // Caffeine pill (cup + remaining time / ∞)
        if let Some(caf) = state.caffeine {
            let label = caf.label();
            let st = TextStyle::semibold(
                &state.config.appearance.font_family,
                10.0,
                with_alpha(state.colors.text_primary, alpha),
            );
            let tw = self.text.measure_width(&label, &st);
            let pill_w = tw + 28.0;
            right_x -= pill_w;
            fill_rounded_rect(
                &mut pm,
                right_x,
                cy - 9.0,
                pill_w,
                18.0,
                9.0,
                with_alpha(Color::WHITE, 0.09 * alpha),
                scale,
                clip,
            );
            crate::render::launcher::draw_glyph(
                &mut pm,
                crate::launcher::Glyph::Cup,
                right_x + 10.5,
                cy,
                12.0,
                with_alpha(state.colors.accent, alpha),
                scale,
                clip,
            );
            self.text.draw_text_centered_y(
                &mut pm,
                &label,
                right_x + 19.0,
                cy - 9.0,
                18.0,
                scale,
                &st,
                clip,
            );
            right_x -= 6.0;
        }

        // Unread notification history badge (subtle monochrome dot + count)
        let unread = state.unread_notification_count();
        if unread > 0 && right_x > cursor_x + 22.0 {
            let label = if unread > 9 {
                "9+".to_string()
            } else {
                unread.to_string()
            };
            let style = TextStyle::semibold(
                &state.config.appearance.font_family,
                10.5,
                with_alpha(state.colors.text_primary, alpha),
            );
            let tw = self.text.measure_width(&label, &style);
            let pill_w = tw + 17.0;
            right_x -= pill_w;
            fill_rounded_rect(
                &mut pm,
                right_x,
                cy - 8.0,
                pill_w,
                16.0,
                8.0,
                with_alpha(Color::WHITE, 0.09 * alpha),
                scale,
                clip,
            );
            fill_circle(
                &mut pm,
                right_x + 6.5,
                cy,
                2.6,
                with_alpha(state.colors.accent, alpha),
                scale,
                clip,
            );
            self.text.draw_text_centered_y(
                &mut pm,
                &label,
                right_x + 12.0,
                slide_y,
                geom.height,
                scale,
                &style,
                clip,
            );
            right_x -= 6.0;
        }

        // DND crescent
        if state.dnd && right_x > cursor_x + 14.0 {
            right_x -= 12.0;
            draw_icon_moon(
                &mut pm,
                right_x + 5.0,
                cy,
                11.0,
                with_alpha(state.colors.accent, 0.9 * alpha),
                scale,
                clip,
            );
            right_x -= 6.0;
        }

        // Offline network alert icon (only shown in compact mode if disconnected)
        if state.config.modules.network
            && state.network.nmcli_available
            && !state.network.connected
            && right_x > cursor_x + 16.0
        {
            right_x -= 14.0;
            draw_icon_wifi(
                &mut pm,
                right_x + 6.0,
                cy,
                12.0,
                0,
                false,
                with_alpha(state.colors.text_secondary, 0.85 * alpha),
                scale,
                clip,
            );
            right_x -= 6.0;
        }

        // Low battery warning pill
        if state.show_low_battery_pill() && right_x > cursor_x + 36.0 {
            let warn_col = with_alpha(state.colors.urgency_critical, alpha);
            let pct = format!("{}%", state.battery.percent);
            let style = TextStyle::medium(&state.config.appearance.font_family, 11.0, warn_col);
            let tw = self.text.measure_width(&pct, &style);
            let pill_w = tw + 22.0;
            right_x -= pill_w;
            fill_rounded_rect(
                &mut pm,
                right_x,
                cy - 8.5,
                pill_w,
                17.0,
                8.5,
                with_alpha(state.colors.urgency_critical, 0.16 * alpha),
                scale,
                clip,
            );
            draw_icon_battery(
                &mut pm,
                right_x + 9.0,
                cy,
                9.0,
                state.battery.percent,
                warn_col,
                scale,
                clip,
            );
            self.text.draw_text_centered_y(
                &mut pm,
                &pct,
                right_x + 18.0,
                slide_y,
                geom.height,
                scale,
                &style,
                clip,
            );
            right_x -= 6.0;
        }

        // Muted speaker or mic badge
        if state.audio_available && state.audio_muted && right_x > cursor_x + 16.0 {
            right_x -= 14.0;
            draw_icon_speaker(
                &mut pm,
                right_x + 6.0,
                cy,
                12.0,
                true,
                with_alpha(state.colors.urgency_critical, 0.92 * alpha),
                scale,
                clip,
            );
            right_x -= 6.0;
        } else if state.audio_available && state.audio_mic_muted && right_x > cursor_x + 16.0 {
            right_x -= 13.0;
            draw_icon_mic(
                &mut pm,
                right_x + 5.5,
                cy,
                11.0,
                true,
                with_alpha(state.colors.text_secondary, 0.9 * alpha),
                scale,
                clip,
            );
            right_x -= 6.0;
        }

        // Active audio-reactive 5-band equalizer (live PCM spectrum or MPRIS fallback)
        if state.show_compact_equalizer() && right_x > cursor_x + 22.0 {
            right_x -= 18.0;
            draw_equalizer(
                &mut pm,
                right_x,
                cy,
                state.eq_bar_levels(),
                with_alpha(state.colors.accent, 0.94 * alpha),
                scale,
                clip,
            );
            right_x -= 7.0;
        }

        // Compact System Tray icons (up to 3 crisp clickable icons on the right)
        if state.config.modules.tray && !state.tray_items.is_empty() {
            let max_tray = state.tray_items.len().min(3);
            let icon_sz = 14.0;
            let step = 18.0;
            for idx in (0..max_tray).rev() {
                if right_x - step <= cursor_x + 42.0 {
                    break;
                }
                right_x -= step;
                let tx = right_x + 2.0;
                let ty = cy - icon_sz * 0.5;
                let hov = state.hovered_action == Some(HitAction::TrayItem(idx));
                if hov {
                    fill_rounded_rect(
                        &mut pm,
                        tx - 2.0,
                        ty - 2.0,
                        icon_sz + 4.0,
                        icon_sz + 4.0,
                        5.0,
                        with_alpha(Color::WHITE, 0.14 * alpha),
                        scale,
                        clip,
                    );
                }
                if let Some(ref icon) = state.tray_items[idx].icon {
                    draw_tray_icon_rgba(&mut pm, icon, tx, ty, icon_sz, alpha, scale, clip);
                } else {
                    fill_rounded_rect(
                        &mut pm,
                        tx,
                        ty,
                        icon_sz,
                        icon_sz,
                        4.0,
                        with_alpha(state.colors.surface_elevated, alpha),
                        scale,
                        clip,
                    );
                    let initial = state.tray_items[idx]
                        .display_label()
                        .chars()
                        .next()
                        .unwrap_or('•')
                        .to_ascii_uppercase()
                        .to_string();
                    let st = TextStyle::semibold(
                        &state.config.appearance.font_family,
                        8.8,
                        with_alpha(state.colors.text_primary, 0.9 * alpha),
                    );
                    let iw = self.text.measure_width(&initial, &st);
                    self.text.draw_text_centered_y(
                        &mut pm,
                        &initial,
                        tx + (icon_sz - iw) * 0.5,
                        ty,
                        icon_sz,
                        scale,
                        &st,
                        clip,
                    );
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(tx - 2.0, 0.0, icon_sz + 4.0, geom.height),
                        action: HitAction::TrayItem(idx),
                    });
                }
            }
            right_x -= 4.0;
        }

        // Center stage: the crab eyes hang below the shell's center; the gap above them
        // hosts the optional companion speech pill.
        if state.config.companion.enabled {
            let gap_left = cursor_x + 4.0;
            let gap_right = right_x - 2.0;
            let gap_w = gap_right - gap_left;
            let mut curious_floor = 0.0;
            if let Some(ref question) = state.companion_question {
                if gap_w >= 72.0 {
                    let pill_h = 19.0;
                    let pill_y = cy - pill_h * 0.5;
                    let q_max = (gap_w - 16.0).max(24.0);
                    let q_style = TextStyle::regular(
                        &state.config.appearance.font_family,
                        10.5,
                        with_alpha(state.colors.text_primary, 0.94 * alpha),
                    )
                    .with_max_width(q_max);
                    let qw = self.text.measure_width(question, &q_style).min(q_max);
                    let pill_w = (qw + 18.0).min(gap_w);
                    let half = pill_w * 0.5;
                    let lo = gap_left + half;
                    let hi = (gap_right - half).max(lo);
                    let pill_cx = geom.center_x.clamp(lo, hi);
                    let pill_x = pill_cx - half;
                    let q_hov = state.hovered_action == Some(HitAction::DismissQuestion);
                    fill_rounded_rect(
                        &mut pm,
                        pill_x,
                        pill_y,
                        pill_w,
                        pill_h,
                        pill_h * 0.5,
                        with_alpha(
                            Color::WHITE,
                            if q_hov { 0.14 * alpha } else { 0.08 * alpha },
                        ),
                        scale,
                        clip,
                    );
                    self.text.draw_text_centered_y(
                        &mut pm,
                        question,
                        pill_x + (pill_w - qw) * 0.5,
                        pill_y,
                        pill_h,
                        scale,
                        &q_style,
                        clip,
                    );
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(pill_x, 0.0, pill_w, geom.height),
                            action: HitAction::DismissQuestion,
                        });
                    }
                    curious_floor = 0.78;
                }
            }
            return Some(EyeAnchor {
                cx: geom.center_x,
                socket_y: geom.height - 0.5,
                eye_scale: 1.12,
                curious_floor,
                flip: 0.0,
            });
        }
        None
    }

    /// Draw the far-left RAM and far-right CPU crab arms hanging from the shell's corners.
    fn render_crab_arms(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
    ) {
        let (r, _) = geom.clamped_radii();
        let shoulder_y = geom.height - 2.0;
        let inset = (r * 0.62).clamp(5.0, 14.0);
        let tuck = state.springs.eye_sleepy.unit_clamped();
        let snap = state.springs.claw_snap.unit_clamped();
        let interactive = matches!(state.mode, NotchMode::Idle);
        let shell = state.colors.background_bottom;
        let mut pm = self.pixmap.as_mut();
        for is_cpu in [false, true] {
            let (side, x, lvl_spring, pct) = if is_cpu {
                (
                    1.0,
                    geom.right() - inset,
                    &state.springs.cpu_level,
                    state.telemetry.cpu_percent,
                )
            } else {
                (
                    -1.0,
                    geom.left() + inset,
                    &state.springs.ram_level,
                    state.telemetry.ram_percent,
                )
            };
            let level = if lvl_spring.current > 0.001 || lvl_spring.target > 0.001 {
                lvl_spring.unit_clamped()
            } else {
                (pct / 100.0).clamp(0.0, 1.0)
            };
            let hovered = state.hovered_action == Some(HitAction::TelemetryBar { is_cpu });
            let arm = CrabArm {
                shoulder: (x, shoulder_y),
                side,
                level,
                tuck,
                snap,
                hovered,
            };
            let col = meter_load_color(pct, state.colors.accent);
            if let Some(b) = draw_crab_arm(&mut pm, &arm, col, shell, alpha, scale) {
                let rect = RectF::new(b.x0, b.y0.max(0.0), b.width(), b.height());
                state.appendage_rects.push(rect);
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect,
                        action: HitAction::TelemetryBar { is_cpu },
                    });
                }
            }
        }
    }

    /// Hub (Concept A + C): composite the Slint layer (cards, pages, arms, legs) over the
    /// crab shell. Returns the standing-eyes anchor in the header.
    fn render_hub(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        shell_clip: Option<&Mask>,
    ) -> Option<EyeAnchor> {
        let anchor = state.config.companion.enabled.then_some(EyeAnchor {
            cx: geom.center_x,
            socket_y: 52.0,
            eye_scale: 1.45,
            curious_floor: 0.0,
            flip: 1.0,
        });
        let body_w = state.hub_body_width();
        let body_h = state.hub_body_height();
        let body_x = geom.center_x - body_w * 0.5;
        // Arms + pills and legs + tabs live outside the shell (only while mostly open).
        let limbs = [
            RectF::new(body_x - 72.0, 44.0, 76.0, 286.0),
            RectF::new(body_x + body_w - 4.0, 44.0, 76.0, 286.0),
            RectF::new(
                body_x + body_w * 0.24 - 70.0,
                body_h - 16.0,
                body_w * 0.52 + 140.0,
                (state.canvas_height as f32 - body_h + 16.0).max(0.0),
            ),
        ];
        let limbs_on = alpha > 0.5;
        // Clip: the shell (so cards never stick out while it shrinks) + the limb areas.
        let clip = shell_clip.map(|m| {
            let mut m = m.clone();
            if limbs_on {
                for r in &limbs {
                    if let Some(rect) = tiny_skia::Rect::from_xywh(r.x, r.y, r.w, r.h) {
                        let path = tiny_skia::PathBuilder::from_rect(rect);
                        m.fill_path(
                            &path,
                            tiny_skia::FillRule::Winding,
                            false,
                            tiny_skia::Transform::from_scale(scale, scale),
                        );
                    }
                }
            }
            m
        });
        if let Some(hub) = self.hub.as_mut() {
            hub.resize(state.canvas_width, state.canvas_height, scale);
            hub.sync(state, &self.hub_inputs, (body_x, body_w, body_h), alpha);
            hub.render();
            if let Some(layer) = hub.layer() {
                self.pixmap.draw_pixmap(
                    0,
                    0,
                    layer.as_ref(),
                    &PixmapPaint {
                        opacity: 1.0,
                        blend_mode: tiny_skia::BlendMode::SourceOver,
                        quality: tiny_skia::FilterQuality::Nearest,
                    },
                    tiny_skia::Transform::identity(),
                    clip.as_ref(),
                );
            }
            state.hub_animating = hub.animating();
        }
        if limbs_on {
            state.appendage_rects.extend(limbs);
        }
        anchor
    }

    /// Render the interactive D-Bus Notification morph card (preserving persistent top-center cat eyes).
    fn render_notification(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) -> Option<EyeAnchor> {
        let slide_y = (1.0 - alpha) * -8.0;
        let eye_anchor = if state.config.companion.enabled {
            Some(EyeAnchor {
                cx: geom.center_x,
                socket_y: 24.0 + slide_y * 0.35,
                eye_scale: 0.92,
                flip: 1.0,
                curious_floor: if state.active_notification.is_some() {
                    0.45
                } else {
                    0.0
                },
            })
        } else {
            None
        };

        let Some(notif) = state.active_notification.clone() else {
            return eye_anchor;
        };

        let mut pm = self.pixmap.as_mut();
        let top_off = if state.config.companion.enabled {
            20.0
        } else {
            0.0
        };
        let pad_x = 16.0;
        let inner_x = geom.left() + pad_x;
        let inner_w = (geom.width - pad_x * 2.0).max(80.0);
        let font = state.config.appearance.font_family.clone();

        let urg_color = match notif.urgency {
            NotificationUrgency::Low => state.colors.urgency_low,
            NotificationUrgency::Normal => state.colors.urgency_normal,
            NotificationUrgency::Critical => state.colors.urgency_critical,
        };

        fill_rounded_rect(
            &mut pm,
            inner_x,
            top_off + 12.0 + slide_y,
            3.0,
            (geom.height - top_off - 28.0).max(20.0),
            1.5,
            with_alpha(urg_color, alpha),
            scale,
            clip,
        );

        let badge_cx = inner_x + 24.0;
        let badge_cy = top_off + 32.0 + slide_y;
        fill_circle(
            &mut pm,
            badge_cx,
            badge_cy,
            14.0,
            with_alpha(urg_color, 0.18 * alpha),
            scale,
            clip,
        );
        let initial = notif
            .app_name
            .chars()
            .find(|c| c.is_alphanumeric())
            .unwrap_or('N')
            .to_uppercase()
            .to_string();
        let init_style = TextStyle::semibold(&font, 13.0, with_alpha(urg_color, alpha));
        let iw = self.text.measure_width(&initial, &init_style);
        self.text.draw_text_centered_y(
            &mut pm,
            &initial,
            badge_cx - iw * 0.5,
            badge_cy - 12.0,
            24.0,
            scale,
            &init_style,
            clip,
        );

        let text_x = inner_x + 46.0;
        let text_w = (inner_w - 50.0).max(60.0);

        let mut header_label = if notif.app_name.is_empty() {
            "Notification".to_string()
        } else {
            notif.app_name.clone()
        };
        if !state.notification_queue.is_empty() {
            header_label.push_str(&format!("  (+{})", state.notification_queue.len()));
        }
        let app_style = TextStyle::regular(
            &font,
            10.5,
            with_alpha(state.colors.text_secondary, 0.9 * alpha),
        )
        .with_max_width(text_w);
        self.text.draw_text(
            &mut pm,
            &header_label,
            text_x,
            top_off + 10.0 + slide_y,
            scale,
            &app_style,
            clip,
        );

        let title_style =
            TextStyle::semibold(&font, 13.0, with_alpha(state.colors.text_primary, alpha))
                .with_max_width(text_w);
        self.text.draw_text(
            &mut pm,
            &notif.summary,
            text_x,
            top_off + 26.0 + slide_y,
            scale,
            &title_style,
            clip,
        );

        if !notif.body.is_empty() {
            let body_style =
                TextStyle::regular(&font, 11.5, with_alpha(state.colors.text_secondary, alpha))
                    .with_max_width(text_w)
                    .with_max_lines(state.config.notifications.max_body_lines.clamp(1, 3));
            self.text.draw_text(
                &mut pm,
                &notif.body,
                text_x,
                top_off + 44.0 + slide_y,
                scale,
                &body_style,
                clip,
            );
        }

        let prog = state.notification_progress();
        let bar_w = inner_w * prog;
        if bar_w > 1.0 {
            fill_rounded_rect(
                &mut pm,
                inner_x,
                geom.height - 6.0 + slide_y,
                bar_w,
                2.0,
                1.0,
                with_alpha(urg_color, 0.65 * alpha),
                scale,
                clip,
            );
        }

        if interactive {
            state.hit_regions.push(HitRegion {
                rect: RectF::new(geom.left(), 0.0, geom.width, geom.height),
                action: HitAction::NotificationPrimary,
            });
        }
        eye_anchor
    }

    /// Render the Transient OSD pill (preserving persistent top-center cat eyes).
    fn render_osd(
        &mut self,
        state: &NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
    ) -> Option<EyeAnchor> {
        let slide_y = (1.0 - alpha) * -5.0;
        let eye_anchor = if state.config.companion.enabled {
            Some(EyeAnchor {
                cx: geom.center_x,
                socket_y: geom.height - 0.5,
                eye_scale: 0.9,
                curious_floor: 0.0,
                flip: 0.0,
            })
        } else {
            None
        };

        let Some(osd) = state.last_osd.as_ref() else {
            return eye_anchor;
        };

        let mut pm = self.pixmap.as_mut();
        let pad_x = 18.0;
        let inner_x = geom.left() + pad_x;
        let inner_w = (geom.width - pad_x * 2.0).max(80.0);
        // Crab eyes hang *below* the OSD pill, so the pill keeps its full height.
        let osd_top = 0.0;
        let osd_band_h = (geom.height - osd_top).max(24.0);
        let cy = osd_top + osd_band_h * 0.5 + slide_y;
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let track_bg = Color::from_rgba(1.0, 1.0, 1.0, 0.13).unwrap();
        let accent = state.colors.accent;

        let (accent_col, label_text, value_text) = match osd {
            OsdKind::Audio { volume, muted } => {
                let col = if *muted {
                    state.colors.urgency_critical
                } else {
                    accent
                };
                draw_icon_speaker(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    *muted,
                    with_alpha(col, alpha),
                    scale,
                    clip,
                );
                let txt = if *muted {
                    "Muted".to_string()
                } else {
                    format!("{volume}%")
                };
                (col, None, txt)
            }
            OsdKind::InternalBrightness { percent } => {
                draw_icon_sun(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    with_alpha(accent, alpha),
                    scale,
                    clip,
                );
                (accent, None, format!("{percent}%"))
            }
            OsdKind::ExternalBrightness { name, percent, .. } => {
                draw_icon_monitor(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    with_alpha(accent, alpha),
                    scale,
                    clip,
                );
                (accent, Some(name.as_str()), format!("{percent}%"))
            }
            OsdKind::KeyboardBacklight { level, max } => {
                draw_icon_kbd_light(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    with_alpha(accent, alpha),
                    scale,
                    clip,
                );
                let txt = if *level == 0 {
                    "Off".to_string()
                } else if *max <= 10 && *max > 0 {
                    format!("{level}/{max}")
                } else {
                    let pct = ((*level as f32 / (*max).max(1) as f32) * 100.0).round() as u8;
                    format!("{pct}%")
                };
                (accent, None, txt)
            }
        };

        let val_style = TextStyle::semibold(&font, 12.5, primary);
        let vw = self.text.measure_width(&value_text, &val_style);
        self.text.draw_text_centered_y(
            &mut pm,
            &value_text,
            inner_x + inner_w - vw,
            osd_top + slide_y,
            osd_band_h,
            scale,
            &val_style,
            clip,
        );

        let bar_x = inner_x + 28.0;
        let bar_w = (inner_w - 28.0 - vw - 12.0).max(40.0);

        if let Some(sub_label) = label_text {
            let lbl_style =
                TextStyle::regular(&font, 10.5, with_alpha(state.colors.text_secondary, alpha))
                    .with_max_width(bar_w);
            self.text.draw_text(
                &mut pm,
                sub_label,
                bar_x,
                osd_top + 4.0 + slide_y,
                scale,
                &lbl_style,
                clip,
            );
            draw_slider(
                &mut pm,
                bar_x,
                cy + 7.5,
                bar_w,
                5.5,
                state.springs.osd_value.unit_clamped(),
                accent_col,
                track_bg,
                false,
                alpha,
                scale,
                clip,
            );
        } else if let OsdKind::KeyboardBacklight { level, max } = osd {
            if *max > 0 && *max <= 10 {
                draw_discrete_blocks(
                    &mut pm, bar_x, cy, bar_w, 9.0, *level, *max, accent_col, track_bg, None,
                    alpha, scale, clip,
                );
            } else {
                draw_slider(
                    &mut pm,
                    bar_x,
                    cy,
                    bar_w,
                    6.5,
                    state.springs.osd_value.unit_clamped(),
                    accent_col,
                    track_bg,
                    false,
                    alpha,
                    scale,
                    clip,
                );
            }
        } else {
            draw_slider(
                &mut pm,
                bar_x,
                cy,
                bar_w,
                6.5,
                state.springs.osd_value.unit_clamped(),
                accent_col,
                track_bg,
                false,
                alpha,
                scale,
                clip,
            );
        }
        eye_anchor
    }
}

fn resolve_shell_glow(state: &NotchState) -> Option<(Color, f32)> {
    let notif_a = state.springs.notif_opacity.unit_clamped();
    if notif_a > 0.05 {
        if let Some(n) = &state.active_notification {
            let c = match n.urgency {
                NotificationUrgency::Low => state.colors.urgency_low,
                NotificationUrgency::Normal => state.colors.urgency_normal,
                NotificationUrgency::Critical => state.colors.urgency_critical,
            };
            return Some((c, notif_a * 0.75));
        }
    }
    let osd_a = state.springs.osd_opacity.unit_clamped();
    if osd_a > 0.05 {
        if let Some(OsdKind::Audio { muted: true, .. }) = &state.last_osd {
            return Some((state.colors.urgency_critical, osd_a * 0.6));
        }
        return Some((state.colors.accent, osd_a * 0.35));
    }
    let hub_a = state.springs.hub_opacity.unit_clamped();
    if hub_a > 0.05 {
        return Some((state.colors.accent, hub_a * 0.25));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::event::{
        ExternalDisplayState, MediaState, NetworkState, NotificationItem, TelemetrySnapshot,
        WifiNetwork, WorkspaceInfo,
    };
    use crate::state::{HubTab, InternalBacklightState, KbdBacklightState};
    use std::path::PathBuf;

    #[test]
    fn renders_all_states_and_hub_tabs_and_settles_to_zero_idle_redraw() {
        let cfg = Config::default();
        let mut state = NotchState::new(cfg);
        state.workspaces = vec![
            WorkspaceInfo {
                id: 1,
                label: "1".into(),
                output: Some("eDP-1".into()),
                active: true,
                occupied: true,
                urgent: false,
            },
            WorkspaceInfo {
                id: 2,
                label: "2".into(),
                output: Some("eDP-1".into()),
                active: false,
                occupied: true,
                urgent: false,
            },
        ];
        state.audio_available = true;
        state.audio_volume = 72;
        state.internal_backlight = Some(InternalBacklightState {
            device: "intel_backlight".into(),
            percent: 80,
            raw: 800,
            max: 1000,
        });
        state.external_displays = vec![ExternalDisplayState {
            bus: 4,
            name: "DELL U2723QE".into(),
            brightness: 65,
        }];
        state.kbd_backlight = Some(KbdBacklightState { level: 2, max: 3 });
        state.media = MediaState {
            active: true,
            bus_name: "org.mpris.MediaPlayer2.spotify".into(),
            player_name: "spotify".into(),
            title: "Midnight City".into(),
            artist: "M83".into(),
            playing: false,
            position_us: 45_000_000,
            length_us: 240_000_000,
            ..MediaState::default()
        };
        state.network = NetworkState {
            nmcli_available: true,
            wifi_enabled: true,
            bluetooth_enabled: true,
            connected: true,
            is_wifi: true,
            active_name: "Studio5G".into(),
            device: "wlan0".into(),
            ip_addr: "192.168.1.42".into(),
            signal: 84,
            wifi_networks: vec![
                WifiNetwork {
                    ssid: "Studio5G".into(),
                    signal: 84,
                    secured: true,
                    in_use: true,
                },
                WifiNetwork {
                    ssid: "GuestNet".into(),
                    signal: 58,
                    secured: true,
                    in_use: false,
                },
            ],
        };
        state.wallpapers = vec![
            PathBuf::from("/home/user/Pictures/Wallpapers/obsidian_peaks.png"),
            PathBuf::from("/home/user/Pictures/Wallpapers/minimal_nord.jpg"),
        ];
        state.telemetry = TelemetrySnapshot {
            cpu_percent: 12.0,
            ram_used_gib: 6.4,
            ram_total_gib: 32.0,
            ram_percent: 20.0,
            net_rx_bps: 1_500_000.0,
            net_tx_bps: 245_000.0,
        };

        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);
        let mut shm_buf = vec![0u8; (state.canvas_width * state.canvas_height * 4) as usize];

        // 1. Idle state
        let (dmg, blit) = renderer.render(&mut state, 1);
        assert!(!dmg.is_empty());
        renderer.blit_to_argb8888(&mut shm_buf, blit);
        assert_eq!(&shm_buf[0..4], &[0, 0, 0, 0]);
        let center_idx = ((state.canvas_width / 2) as usize + 8 * state.canvas_width as usize) * 4;
        assert!(shm_buf[center_idx + 3] > 180);

        // Seed notification history (recorded even while DND suppresses popups)
        state.dnd = true;
        for (id, app, summary) in [
            (11, "Firefox", "Download complete"),
            (12, "Discord", "New message from Ada"),
            (13, "System", "Updates available"),
            (14, "Spotify", "Now playing: Midnight City"),
            (15, "Cargo", "Build finished"),
        ] {
            assert!(!state.push_notification(NotificationItem {
                id,
                app_name: app.into(),
                summary: summary.into(),
                body: "Details body text".into(),
                urgency: NotificationUrgency::Normal,
                timeout_ms: Some(4000),
                has_default_action: false,
            }));
        }
        state.dnd = false;
        assert_eq!(state.notification_history.len(), 5);
        assert_eq!(state.unread_notification_count(), 5);
        assert_eq!(state.history_page_count(), 2);
        let (_, _) = renderer.render(&mut state, 1);

        // 2. Expanded Hub — all five tabs
        state.set_mode(NotchMode::ExpandedHub);
        for tab in [
            HubTab::Controls,
            HubTab::Network,
            HubTab::Calendar,
            HubTab::Alerts,
            HubTab::Settings,
        ] {
            state.set_hub_tab(tab);
            for _ in 0..240 {
                if !state.tick_animations(1.0 / 60.0) {
                    break;
                }
            }
            assert!(!state.needs_animation_frame());
            let (tab_dmg, _) = renderer.render(&mut state, 1);
            assert!(tab_dmg.height > 150);
            assert!(!state.hit_regions.is_empty());
        }
        assert_eq!(state.unread_notification_count(), 0);

        // Calendar navigation wraps across years
        state.calendar_year = 2026;
        state.calendar_month = 1;
        state.calendar_prev_month();
        assert_eq!((state.calendar_year, state.calendar_month), (2025, 12));
        state.calendar_next_month();
        state.calendar_next_month();
        assert_eq!((state.calendar_year, state.calendar_month), (2026, 2));

        // History paging / dismiss / clear
        state.history_next_page();
        assert_eq!(state.notif_history_page, 1);
        assert!(state.remove_history_item(4));
        assert_eq!(state.notif_history_page, 0);
        state.clear_notification_history();
        assert!(state.notification_history.is_empty());

        // 3. Notification & OSD
        state.set_mode(NotchMode::Idle);
        assert!(state.push_notification(NotificationItem {
            id: 1,
            app_name: "Cargo".into(),
            summary: "Release Ready".into(),
            body: "BarCrab compiled cleanly.".into(),
            urgency: NotificationUrgency::Normal,
            timeout_ms: Some(4000),
            has_default_action: true,
        }));
        for _ in 0..60 {
            state.tick_animations(1.0 / 60.0);
        }
        assert!(!renderer.render(&mut state, 1).0.is_empty());

        state.trigger_osd(OsdKind::KeyboardBacklight { level: 2, max: 3 });
        for _ in 0..60 {
            state.tick_animations(1.0 / 60.0);
        }
        assert!(!renderer.render(&mut state, 1).0.is_empty());
    }

    #[test]
    fn collapse_leaves_zero_ghost_pixels_outside_notch() {
        let mut state = NotchState::new(Config::default());
        state.network = NetworkState {
            nmcli_available: true,
            wifi_enabled: true,
            bluetooth_enabled: false,
            connected: true,
            is_wifi: true,
            active_name: "Studio5G".into(),
            device: "wlan0".into(),
            ip_addr: "192.168.1.42".into(),
            signal: 89,
            wifi_networks: ["Studio5G", "GSBWIFI", "Galaxy S25+", "Gizli Ag", "IKOS_K7"]
                .iter()
                .enumerate()
                .map(|(i, ssid)| WifiNetwork {
                    ssid: (*ssid).into(),
                    signal: 90 - (i as u8) * 10,
                    secured: true,
                    in_use: i == 0,
                })
                .collect(),
        };

        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);
        let buf_len = (state.canvas_width * state.canvas_height * 4) as usize;
        let mut stale_shm = vec![0xFFu8; buf_len];

        // Expand to Network tab and settle completely
        state.set_mode(NotchMode::ExpandedHub);
        state.set_hub_tab(HubTab::Network);
        for _ in 0..240 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        let (_, blit) = renderer.render(&mut state, 1);
        renderer.blit_to_argb8888(&mut stale_shm, blit);

        // Collapse back to Idle and verify EVERY frame (mid-animation & settled) has
        // zero leaked glyph/shadow pixels outside the active notch bounds!
        state.set_mode(NotchMode::Idle);
        let bw = state.canvas_width as i32;
        let bh = state.canvas_height as i32;
        for _ in 0..240 {
            let moving = state.tick_animations(1.0 / 60.0);
            let (_, blit_rect) = renderer.render(&mut state, 1);
            // Simulate a reused triple-buffered wl_shm slot containing stale pixels
            let mut reused_slot = stale_shm.clone();
            renderer.blit_to_argb8888(&mut reused_slot, blit_rect);

            let bounds = state
                .current_geometry()
                .logical_paint_bounds()
                .clamp(bw, bh);
            // Hanging crab eyes & arms are legitimately painted below the shell; they are
            // tracked as appendage rects (merged into damage + input regions).
            let appendages: Vec<IntRect> = state
                .appendage_rects
                .iter()
                .map(|r| {
                    IntRect::new(
                        r.x.floor() as i32 - 3,
                        r.y.floor() as i32 - 3,
                        r.w.ceil() as i32 + 6,
                        r.h.ceil() as i32 + 6,
                    )
                })
                .collect();
            let pix = renderer.pixmap.data();
            for y in 0..bh {
                for x in 0..bw {
                    let in_rect = |b: &IntRect| {
                        x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height
                    };
                    let inside = in_rect(&bounds) || appendages.iter().any(in_rect);
                    if !inside {
                        let idx = ((y * bw + x) * 4) as usize;
                        assert_eq!(
                            &pix[idx..idx + 4],
                            &[0, 0, 0, 0],
                            "leaked pixmap pixel at ({x}, {y}) outside {bounds:?}"
                        );
                        assert_eq!(
                            &reused_slot[idx..idx + 4],
                            &[0, 0, 0, 0],
                            "leaked SHM pixel at ({x}, {y}) outside {bounds:?}"
                        );
                    }
                }
            }
            if !moving {
                break;
            }
        }
    }

    #[test]
    fn renders_persistent_cat_eyes_edge_meters_tray_and_monitor_controls() {
        use crate::event::{NotificationItem, OutputOption, TrayItem};
        let mut state = NotchState::new(Config::default());
        state.telemetry.ram_percent = 82.0;
        state.telemetry.cpu_percent = 24.0;
        state.sync_telemetry_springs();
        state.set_eye_look(0.5, 0.4);
        state.update_audio_spectrum([0.9, 0.7, 0.5, 0.4, 0.2], true);
        state.tray_items.push(TrayItem {
            service: ":1.1/StatusNotifierItem".into(),
            bus_name: ":1.1".into(),
            object_path: "/StatusNotifierItem".into(),
            id: "discord".into(),
            title: "Discord".into(),
            tooltip: "Discord".into(),
            status: "Active".into(),
            item_is_menu: false,
            menu_path: String::new(),
            icon: None,
        });
        state.available_outputs = vec![
            OutputOption {
                name: "eDP-1".into(),
                description: "Internal".into(),
                width: 1920,
                height: 1080,
            },
            OutputOption {
                name: "DP-1".into(),
                description: "External".into(),
                width: 2560,
                height: 1440,
            },
        ];
        assert!(state.ask_companion_question(true));
        state.trigger_blink(true);
        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);
        for _ in 0..240 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        assert!(state.blink_phase.is_none());
        let (dmg, _) = renderer.render(&mut state, 1);
        assert!(!dmg.is_empty());
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::TelemetryBar { is_cpu: false }));
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::TelemetryBar { is_cpu: true }));
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::PokeCompanion));
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::DismissQuestion));
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::TrayItem(0)));

        // Verify ExpandedHub preserves persistent cat eyes (PokeCompanion) + monitor/eyes controls
        state.set_mode(NotchMode::ExpandedHub);
        state.set_hub_tab(HubTab::Settings);
        for _ in 0..240 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        renderer.render(&mut state, 1);
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::PokeCompanion));
        // Hub controls themselves are Slint widgets now: the arms/legs areas must be
        // registered as appendages so they are clickable outside the shell.
        assert!(state.appendage_rects.len() >= 3);

        // Verify Notification mode renders persistent top-center cat eyes cleanly above card content
        state.set_mode(NotchMode::Idle);
        state.push_notification(NotificationItem {
            id: 42,
            app_name: "Discord".into(),
            summary: "Yeni mesaj".into(),
            body: "Konsept B gözleri harika görünüyor!".into(),
            urgency: NotificationUrgency::Normal,
            timeout_ms: Some(5000),
            has_default_action: true,
        });
        for _ in 0..240 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        let (ndmg, _) = renderer.render(&mut state, 1);
        assert!(!ndmg.is_empty());
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::NotificationPrimary));
    }

    #[test]
    fn tight_gap_and_narrow_widget_clamps_never_panic() {
        use crate::event::TrayItem;
        use crate::lock::config::LockConfig;
        use crate::lock::render::LockRenderer;
        use crate::lock::state::LockState;

        let mut cfg = Config::default();
        cfg.companion.enabled = true;
        cfg.modules.telemetry = true;
        cfg.modules.tray = true;
        let mut state = NotchState::new(cfg);
        state.set_output_width(2560, true);
        state.clock_text = "14:28".into();
        state.workspaces = (1..=6)
            .map(|id| WorkspaceInfo {
                id,
                label: id.to_string(),
                output: Some("HDMI-A-1".into()),
                active: id == 1,
                occupied: id <= 4,
                urgent: false,
            })
            .collect();
        state.tray_items = (0..3)
            .map(|i| TrayItem {
                service: format!(":1.{i}/StatusNotifierItem"),
                bus_name: format!(":1.{i}"),
                object_path: "/StatusNotifierItem".into(),
                id: format!("app-{i}"),
                title: format!("App {i}"),
                tooltip: format!("App {i}"),
                status: "Active".into(),
                item_is_menu: false,
                menu_path: String::new(),
                icon: None,
            })
            .collect();

        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);

        // Sweep idle width in 1px steps so the center eye gap crosses the exact 34.0..38.0 zone
        // (including the 34.77 / 36.84 / 37.02 px crash widths reported on HDMI-A-1).
        for w in 150..=360 {
            state.springs.width.snap(w as f32);
            renderer.render(&mut state, 1);
        }

        // Sweep ExpandedHub width with 9 workspaces so header gap crosses 34.0..36.0.
        state.set_mode(NotchMode::ExpandedHub);
        state.workspaces = (1..=9)
            .map(|id| WorkspaceInfo {
                id,
                label: id.to_string(),
                output: Some("HDMI-A-1".into()),
                active: id == 1,
                occupied: true,
                urgent: false,
            })
            .collect();
        for w in 180..=440 {
            state.springs.width.snap(w as f32);
            renderer.render(&mut state, 1);
        }

        // Narrow sliders (< 2 * thumb_r) must never panic in draw_slider / draw_hue_bar.
        let mut pm = Pixmap::new(128, 64).unwrap();
        let mut pm_mut = pm.as_mut();
        for w in [0.0_f32, 1.0, 4.0, 8.0, 12.0, 40.0] {
            widgets::draw_slider(
                &mut pm_mut,
                10.0,
                20.0,
                w,
                8.0,
                0.5,
                Color::WHITE,
                Color::BLACK,
                true,
                1.0,
                1.0,
                None,
            );
            widgets::draw_hue_bar(&mut pm_mut, 10.0, 40.0, w, 8.0, 0.5, true, 1.0, 1.0, None);
        }

        // Small preview lockscreen window (320x240) must never panic on pill_y clamp.
        let mut lock_renderer = LockRenderer::new();
        let lock_state = LockState::new(LockConfig::default(), true, Some("1234"));
        let mut lock_pm = Pixmap::new(320, 240).unwrap();
        lock_renderer.render_surface(
            &mut lock_pm.as_mut(),
            320.0,
            240.0,
            1,
            &lock_state,
            None,
            true,
        );
    }

    #[test]
    #[ignore]
    fn export_v016_dodge_previews() {
        use crate::state::BarHorizontalPos;
        use tiny_skia::{PixmapPaint, Transform};

        let out_dir = std::env::var("BARCRAB_PREVIEW_DIR").unwrap_or_else(|_| "/tmp".into());
        let scale = 2i32;
        let screen_w = 1280u32;

        let mut cfg = Config::default();
        cfg.geometry.dodge_edge_padding = 20;
        let mut state = NotchState::new(cfg);
        state.set_output_width(screen_w, true);
        state.clock_text = "22:48".into();
        state.telemetry.cpu_percent = 38.0;
        state.telemetry.ram_percent = 54.0;
        state.telemetry.ram_used_gib = 8.6;
        state.telemetry.ram_total_gib = 16.0;
        state.workspaces = vec![
            WorkspaceInfo {
                id: 1,
                label: "1".into(),
                output: Some("DP-1".into()),
                active: true,
                occupied: true,
                urgent: false,
            },
            WorkspaceInfo {
                id: 2,
                label: "2".into(),
                output: Some("DP-1".into()),
                active: false,
                occupied: true,
                urgent: false,
            },
            WorkspaceInfo {
                id: 3,
                label: "3".into(),
                output: Some("DP-1".into()),
                active: false,
                occupied: false,
                urgent: false,
            },
        ];

        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);

        // Helper to composite the moved BarCrab layer surface onto a 1280px mock browser top-bar
        let composite_strip = |renderer: &mut Renderer, state: &mut NotchState, strip_h: u32| {
            renderer.render(state, scale);
            let mut desktop = Pixmap::new(screen_w * scale as u32, strip_h * scale as u32).unwrap();
            desktop.fill(Color::from_rgba8(18, 20, 27, 255));
            // Mock browser tab strip along the top 36px so uncovered top-center tabs are clearly visible!
            let mut pm = desktop.as_mut();
            fill_rounded_rect(
                &mut pm,
                0.0,
                0.0,
                screen_w as f32,
                36.0,
                0.0,
                Color::from_rgba8(24, 27, 36, 255),
                scale as f32,
                None,
            );
            for i in 0..5 {
                let tx = 410.0 + i as f32 * 96.0;
                let active = i == 2;
                fill_rounded_rect(
                    &mut pm,
                    tx,
                    6.0,
                    88.0,
                    24.0,
                    7.0,
                    if active {
                        Color::from_rgba8(48, 54, 72, 255)
                    } else {
                        Color::from_rgba8(32, 36, 48, 255)
                    },
                    scale as f32,
                    None,
                );
            }
            let margin = state.surface_left_margin();
            let paint = PixmapPaint::default();
            desktop.draw_pixmap(
                margin * scale,
                0,
                renderer.pixmap.as_ref(),
                &paint,
                Transform::identity(),
                None,
            );
            desktop
        };

        // 1. Dodged Left (after right-clicking right half from Center -> slides left, top-center tabs fully open!)
        state.set_dock_pos(BarHorizontalPos::Left);
        for _ in 0..180 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        let img_left = composite_strip(&mut renderer, &mut state, 86);
        img_left
            .save_png(format!("{out_dir}/barcrab_v6_dodge_left.png"))
            .unwrap();

        // 2. Dodged Right (mid-flight inertia glance + settled right edge)
        state.set_dock_pos(BarHorizontalPos::Right);
        for _ in 0..180 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        let img_right = composite_strip(&mut renderer, &mut state, 86);
        img_right
            .save_png(format!("{out_dir}/barcrab_v6_dodge_right.png"))
            .unwrap();

        // 3. Expanded Hub while docked Right -> cleanly clamped inside screen right edge!
        state.set_mode(NotchMode::ExpandedHub);
        state.set_hub_tab(HubTab::Controls);
        for _ in 0..240 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        let img_hub = composite_strip(&mut renderer, &mut state, 420);
        img_hub
            .save_png(format!("{out_dir}/barcrab_v6_dodge_right_hub.png"))
            .unwrap();
    }

    #[test]
    #[ignore]
    fn export_v018_previews() {
        use crate::event::TrayIconRgba;
        use crate::launcher::desktop::{DesktopAction, DesktopEntry};
        use crate::launcher::{LauncherTab, PowerAction};
        use crate::state::{AlbumArt, CaffeineState, TimerKind, TimerState};
        use std::time::{Duration, Instant};
        use tiny_skia::{PixmapPaint, Transform};

        let out_dir = std::env::var("BARCRAB_PREVIEW_DIR").unwrap_or_else(|_| "/tmp".into());
        let scale = 2i32;
        let screen_w = 1280u32;

        let mut state = NotchState::new(Config::default());
        state.set_output_width(screen_w, true);
        state.clock_text = "22:48".into();
        state.date_text = "Pzt 30 Kas".into();
        state.telemetry.cpu_percent = 63.0;
        state.telemetry.ram_percent = 41.0;
        state.telemetry.ram_used_gib = 6.6;
        state.telemetry.ram_total_gib = 16.0;
        state.sync_telemetry_springs();
        state.workspaces = (1..=4)
            .map(|i| WorkspaceInfo {
                id: i,
                label: i.to_string(),
                output: None,
                active: i == 1,
                occupied: i <= 2,
                urgent: false,
            })
            .collect();
        let app = |name: &str, generic: &str, actions: Vec<DesktopAction>| DesktopEntry {
            id: format!("{}.desktop", name.to_lowercase().replace(' ', "-")),
            name: name.into(),
            generic_name: generic.into(),
            comment: String::new(),
            keywords: String::new(),
            exec: name.to_lowercase(),
            icon: String::new(),
            terminal: false,
            path: PathBuf::from("/x"),
            actions,
        };
        state.launcher.apps = vec![
            app(
                "Firefox",
                "Web tarayıcı",
                vec![DesktopAction {
                    name: "Yeni özel pencere".into(),
                    exec: "firefox --private-window".into(),
                }],
            ),
            app("GNOME Firmware", "Aygıt yazılımı güncelleyici", vec![]),
            app("Firewall Yapılandırması", "Sistem", vec![]),
            app("File Roller", "Arşiv yöneticisi", vec![]),
            app("Kitty", "Terminal", vec![]),
        ];
        state.launcher.apps_loaded = true;
        for t in [
            "git push origin main",
            "barcrab ctl dodge toggle",
            "bcd28a63914480f5802314d0163e6e95b663",
            "https://github.com/mustafabayramguven/BarCrab",
        ] {
            state.clipboard.push(t.into());
        }
        // Synthetic warm album cover (no copyrighted art)
        let mut px = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64u32 {
            for x in 0..64u32 {
                let sun = ((x as f32 - 24.0).powi(2) + (y as f32 - 22.0).powi(2)).sqrt() < 15.0;
                let hill = y as f32 > 44.0 - 8.0 * ((x as f32) / 64.0 * 3.1).sin();
                let c = if hill {
                    [122u8, 59, 29]
                } else if sun {
                    [242, 193, 78]
                } else {
                    [217, 130, 43]
                };
                px.extend_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        let art = TrayIconRgba {
            width: 64,
            height: 64,
            pixels: px,
        };

        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);
        let settle = |state: &mut NotchState| {
            for _ in 0..300 {
                if !state.tick_animations(1.0 / 60.0) {
                    break;
                }
            }
        };
        let shot = |renderer: &mut Renderer, state: &mut NotchState, h: u32, name: &str| {
            // Some springs (claw rail) take their target from layout during
            // render, so render once, let them settle, then capture.
            renderer.render(state, scale);
            for _ in 0..300 {
                if !state.tick_animations(1.0 / 60.0) {
                    break;
                }
            }
            renderer.render(state, scale);
            let mut desktop = Pixmap::new(screen_w * scale as u32, h * scale as u32).unwrap();
            desktop.fill(Color::from_rgba8(36, 39, 46, 255));
            let margin = state.surface_left_margin();
            desktop.draw_pixmap(
                margin * scale,
                0,
                renderer.pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            desktop
                .save_png(format!("{out_dir}/barcrab_v018_{name}.png"))
                .unwrap();
        };

        settle(&mut state);
        shot(&mut renderer, &mut state, 90, "1_idle");

        state.dnd = true;
        state.sync_spring_targets();
        settle(&mut state);
        shot(&mut renderer, &mut state, 90, "2_dnd");
        state.dnd = false;

        state.media = crate::event::MediaState {
            active: true,
            title: "Gece Treni".into(),
            artist: "Kumsal Yankı".into(),
            playing: true,
            position_us: 102_000_000,
            length_us: 245_000_000,
            ..crate::event::MediaState::default()
        };
        state.album_art = Some(AlbumArt {
            url: "file:///x".into(),
            image: art,
            dominant: Color::from_rgba8(217, 130, 43, 255),
        });
        state.springs.media_progress.snap(state.media.progress());
        state.timer = Some(TimerState {
            kind: TimerKind::Focus,
            started: Instant::now() - Duration::from_secs(47),
            total: Duration::from_secs(25 * 60),
        });
        state.caffeine = Some(CaffeineState {
            since: Instant::now(),
            until: Some(Instant::now() + Duration::from_secs(118 * 60)),
        });
        state.springs.eye_alert.set_target(1.0);
        state.sync_spring_targets();
        settle(&mut state);
        shot(&mut renderer, &mut state, 90, "3_playing_timer_caffeine");

        state.set_mode(NotchMode::ExpandedHub);
        state.set_hub_tab(HubTab::Controls);
        state.seek_preview = Some(0.42);
        settle(&mut state);
        shot(&mut renderer, &mut state, 470, "4_hub_media");

        // Hub pages (Slint)
        state.network = crate::event::NetworkState {
            nmcli_available: true,
            wifi_enabled: true,
            bluetooth_enabled: true,
            connected: true,
            is_wifi: true,
            active_name: "Yurt-5G".into(),
            device: "wlan0".into(),
            ip_addr: "10.0.4.27".into(),
            signal: 78,
            wifi_networks: [
                ("Yurt-5G", 78, true, true),
                ("Kampus", 64, true, false),
                ("Misafir", 41, false, false),
                ("Kat3_Ortak", 22, true, false),
            ]
            .iter()
            .map(|(s, g, sec, u)| crate::event::WifiNetwork {
                ssid: (*s).into(),
                signal: *g,
                secured: *sec,
                in_use: *u,
            })
            .collect(),
        };
        state.set_hub_tab(HubTab::Network);
        settle(&mut state);
        shot(&mut renderer, &mut state, 470, "4b_hub_network");
        state.set_hub_tab(HubTab::Calendar);
        settle(&mut state);
        shot(&mut renderer, &mut state, 470, "4c_hub_calendar");
        for (i, (app, sum)) in [
            ("Telegram", "Ahmet: akşam çıkıyor muyuz?"),
            ("Pomodoro", "Odak bitti, 5 dk mola"),
            ("Firefox", "İndirme tamamlandı"),
        ]
        .iter()
        .enumerate()
        {
            state.push_notification(crate::event::NotificationItem {
                id: 900 + i as u32,
                app_name: (*app).into(),
                summary: (*sum).into(),
                body: "Detaylar için tıklayın".into(),
                urgency: crate::event::NotificationUrgency::Normal,
                timeout_ms: Some(1),
                has_default_action: false,
            });
        }
        state.set_mode(NotchMode::ExpandedHub);
        state.set_hub_tab(HubTab::Alerts);
        settle(&mut state);
        shot(&mut renderer, &mut state, 470, "4d_hub_alerts");
        state.set_hub_tab(HubTab::Settings);
        settle(&mut state);
        shot(&mut renderer, &mut state, 470, "4e_hub_settings");
        state.set_hub_tab(HubTab::Controls);
        state.seek_preview = None;
        state.springs.eye_alert.set_target(0.0);

        state.launcher.open(LauncherTab::Apps);
        state.launcher.push_text("fir");
        state.launcher.refresh(&state.clipboard);
        state.set_mode(NotchMode::Launcher);
        settle(&mut state);
        shot(&mut renderer, &mut state, 480, "5_spotlight_apps");

        state.launcher.clear_query();
        state.launcher.push_text("= 12 * 7 + 3");
        state.launcher.push_calc_history("sqrt(2)", "1.414213562");
        state.launcher.push_calc_history("2 ^ 10", "1024");
        state.launcher.refresh(&state.clipboard);
        state.sync_spring_targets();
        settle(&mut state);
        shot(&mut renderer, &mut state, 480, "6_spotlight_calc");

        state.launcher.set_tab(LauncherTab::Power);
        state.launcher.refresh(&state.clipboard);
        state.launcher.select(4);
        let _ = state.launcher.press_power(PowerAction::Shutdown);
        state.springs.eye_worried.set_target(1.0);
        state.sync_spring_targets();
        settle(&mut state);
        shot(&mut renderer, &mut state, 480, "7_spotlight_power");
        state.springs.eye_worried.set_target(0.0);

        state.launcher.set_tab(LauncherTab::Clipboard);
        state.launcher.refresh(&state.clipboard);
        state.launcher.select(1);
        state.sync_spring_targets();
        settle(&mut state);
        shot(&mut renderer, &mut state, 480, "8_spotlight_clipboard");
    }
}
