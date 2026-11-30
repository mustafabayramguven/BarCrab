//! Pure-CPU frame composer using `tiny-skia` + `cosmic-text` with damage tracking,
//! unified minimalist monochrome styling, and direct RGBA -> `wl_shm` ARGB8888 blitting.

pub mod crab;
pub mod launcher;
pub mod notch;
pub mod text;
pub mod widgets;

use chrono::{Datelike, Local, NaiveDate};
use tiny_skia::{Color, Mask, Pixmap, PixmapMut};

use crate::config::{parse_hex_color, with_alpha, AnimationPreset, ACCENT_SWATCHES, THEME_PRESETS};
use crate::event::NotificationUrgency;
use crate::eyes::{draw_crab_eyes, EyePose, EyeStyle};
use crate::render::crab::{draw_crab_arm, CrabArm};
use crate::render::notch::{paint_notch_shell, IntRect, NotchGeometry};
use crate::render::text::{TextRenderer, TextStyle};
use crate::render::widgets::{
    draw_discrete_blocks, draw_equalizer, draw_hue_bar, draw_icon_battery, draw_icon_bluetooth,
    draw_icon_chevron, draw_icon_close, draw_icon_ethernet, draw_icon_kbd_light, draw_icon_lock,
    draw_icon_media_next, draw_icon_media_play_pause, draw_icon_media_prev, draw_icon_mic,
    draw_icon_monitor, draw_icon_moon, draw_icon_speaker, draw_icon_sun, draw_icon_wallpaper,
    draw_icon_wifi, draw_rgba_rounded, draw_slider, draw_tray_icon_rgba, fill_circle,
    fill_rounded_rect, fill_rounded_rect_glow, meter_load_color, stroke_rounded_rect,
};
use crate::state::{
    DragTarget, HitAction, HitRegion, HubTab, NotchMode, NotchState, NotificationHistoryEntry,
    OsdKind, RectF, HISTORY_PAGE_SIZE,
};
use crate::telemetry::format_net_speed;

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
}

impl Renderer {
    pub fn new(width: u32, height: u32) -> Self {
        let pixmap = Pixmap::new(width.max(1), height.max(1)).expect("allocate render pixmap");
        Self {
            pixmap,
            text: TextRenderer::new(),
            last_painted_rect: None,
            app_icons: launcher::AppIconCache::default(),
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
        let hub_eye_anchor = if hub_alpha > 0.015 {
            self.render_expanded_hub(
                state,
                &geom,
                hub_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::ExpandedHub),
            )
        } else {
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

        // Far-left RAM / far-right CPU crab arms hanging from the shell's lower corners
        // (compact mode only; they fold away with the compact layer's opacity).
        state.appendage_rects.clear();
        if compact_alpha > 0.015 && state.config.modules.telemetry && geom.width >= 150.0 {
            self.render_crab_arms(state, &geom, compact_alpha, scale_f);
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

    /// Render the Expanded Hub shell (Header + Segmented Tabs + active tab body).
    fn render_expanded_hub(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) -> Option<EyeAnchor> {
        let slide_y = (1.0 - alpha) * -10.0;
        let pad_x = 18.0;
        let inner_x = geom.left() + pad_x;
        let inner_w = (geom.width - pad_x * 2.0).max(80.0);
        let mut y = 11.0 + slide_y;

        let font = state.config.appearance.font_family.clone();
        let base_size = state.config.appearance.font_size;
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);

        // --- 1. Header Row: Workspaces (left) | DND + Clock (right) ---
        let header_h = 22.0;
        let header_cy = y + header_h * 0.5;
        let mut wx = inner_x;
        let mut hub_eye_anchor = None;

        {
            let mut pm = self.pixmap.as_mut();
            if state.config.modules.workspaces && !state.workspaces.is_empty() {
                for ws in state.workspaces.iter().take(8) {
                    let is_hov = state.hovered_action == Some(HitAction::Workspace(ws.id));
                    let pill_w = if ws.active { 24.0 } else { 19.0 };
                    let bg = if ws.active {
                        with_alpha(accent, alpha)
                    } else if is_hov {
                        with_alpha(Color::WHITE, 0.16 * alpha)
                    } else if ws.occupied {
                        elevated
                    } else {
                        with_alpha(Color::WHITE, 0.05 * alpha)
                    };
                    fill_rounded_rect(&mut pm, wx, y + 1.0, pill_w, 20.0, 10.0, bg, scale, clip);

                    let text_col = if ws.active {
                        with_alpha(Color::from_rgba8(11, 13, 18, 255), alpha)
                    } else {
                        with_alpha(
                            state.colors.text_primary,
                            if ws.occupied {
                                0.88 * alpha
                            } else {
                                0.45 * alpha
                            },
                        )
                    };
                    let label_style = TextStyle::semibold(&font, 11.0, text_col);
                    let lw = self.text.measure_width(&ws.label, &label_style);
                    self.text.draw_text_centered_y(
                        &mut pm,
                        &ws.label,
                        wx + (pill_w - lw) * 0.5,
                        y + 1.0,
                        20.0,
                        scale,
                        &label_style,
                        clip,
                    );
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(wx, y, pill_w, header_h),
                            action: HitAction::Workspace(ws.id),
                        });
                    }
                    wx += pill_w + 5.0;
                }
            } else {
                let title_style = TextStyle::semibold(&font, 12.0, secondary);
                self.text.draw_text_centered_y(
                    &mut pm,
                    "BarCrab",
                    wx,
                    y,
                    header_h,
                    scale,
                    &title_style,
                    clip,
                );
                wx += 56.0;
            }

            // Clock + DND pill
            let clock_style = TextStyle::semibold(&font, base_size + 0.5, primary);
            let clock_w = self.text.measure_width(&state.clock_text, &clock_style);
            let clock_x = inner_x + inner_w - clock_w;
            self.text.draw_text_centered_y(
                &mut pm,
                &state.clock_text,
                clock_x,
                y,
                header_h,
                scale,
                &clock_style,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(clock_x - 4.0, y, clock_w + 8.0, header_h),
                    action: HitAction::SelectTab(HubTab::Calendar),
                });
            }

            let dnd_w = 24.0;
            let dnd_x = clock_x - dnd_w - 8.0;
            let dnd_hov = state.hovered_action == Some(HitAction::ToggleDnd);
            let dnd_bg = if state.dnd {
                with_alpha(accent, 0.22 * alpha)
            } else if dnd_hov {
                with_alpha(Color::WHITE, 0.14 * alpha)
            } else {
                elevated
            };
            fill_rounded_rect(
                &mut pm,
                dnd_x,
                y + 1.0,
                dnd_w,
                20.0,
                10.0,
                dnd_bg,
                scale,
                clip,
            );
            draw_icon_moon(
                &mut pm,
                dnd_x + dnd_w * 0.5,
                header_cy,
                10.5,
                if state.dnd {
                    with_alpha(accent, alpha)
                } else {
                    secondary
                },
                scale,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(dnd_x, y, dnd_w, header_h),
                    action: HitAction::ToggleDnd,
                });
            }

            // Keep Concept B shadow-cat eyes anchored right in the obsidian gap of the Hub header
            let gap_l = wx + 8.0;
            let gap_r = dnd_x - 8.0;
            let hub_gap = gap_r - gap_l;
            if state.config.companion.enabled && hub_gap >= 34.0 {
                let half_eye = (hub_gap * 0.5).min(18.0);
                let lo = gap_l + half_eye;
                let hi = (gap_r - half_eye).max(lo);
                let eyes_cx = geom.center_x.clamp(lo, hi);
                let eye_scale = (hub_gap / 38.0).clamp(0.84, 0.96);
                hub_eye_anchor = Some(EyeAnchor {
                    cx: eyes_cx,
                    socket_y: y + header_h + 1.0,
                    eye_scale,
                    curious_floor: 0.0,
                    flip: 1.0,
                });
            }
        }

        y += header_h + 7.0;

        // --- 2. Segmented Tab Bar: Controls | Network | Calendar | Alerts | Settings ---
        let tab_bar_h = 22.0;
        {
            let mut pm = self.pixmap.as_mut();
            fill_rounded_rect(
                &mut pm,
                inner_x,
                y,
                inner_w,
                tab_bar_h,
                8.0,
                with_alpha(Color::WHITE, 0.055 * alpha),
                scale,
                clip,
            );
            let tabs = [
                (HubTab::Controls, "Controls"),
                (HubTab::Network, "Network"),
                (HubTab::Calendar, "Calendar"),
                (HubTab::Alerts, "Alerts"),
                (HubTab::Settings, "Settings"),
            ];
            let unread = state.unread_notification_count();
            let seg_w = (inner_w - 4.0) / tabs.len() as f32;
            for (i, (tab, label)) in tabs.iter().enumerate() {
                let tx = inner_x + 2.0 + i as f32 * seg_w;
                let active = state.hub_tab == *tab;
                let hovered = state.hovered_action == Some(HitAction::SelectTab(*tab));
                if active {
                    fill_rounded_rect(
                        &mut pm,
                        tx,
                        y + 2.0,
                        seg_w,
                        tab_bar_h - 4.0,
                        6.5,
                        with_alpha(accent, 0.18 * alpha),
                        scale,
                        clip,
                    );
                    stroke_rounded_rect(
                        &mut pm,
                        tx + 0.5,
                        y + 2.5,
                        seg_w - 1.0,
                        tab_bar_h - 5.0,
                        6.0,
                        0.8,
                        with_alpha(accent, 0.28 * alpha),
                        scale,
                        clip,
                    );
                } else if hovered {
                    fill_rounded_rect(
                        &mut pm,
                        tx,
                        y + 2.0,
                        seg_w,
                        tab_bar_h - 4.0,
                        6.5,
                        with_alpha(Color::WHITE, 0.08 * alpha),
                        scale,
                        clip,
                    );
                }
                let t_style =
                    TextStyle::medium(&font, 11.0, if active { primary } else { secondary });
                let lw = self.text.measure_width(label, &t_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    label,
                    tx + (seg_w - lw) * 0.5,
                    y,
                    tab_bar_h,
                    scale,
                    &t_style,
                    clip,
                );
                // Subtle unread indicator dot on the Alerts tab
                if *tab == HubTab::Alerts && unread > 0 && !active {
                    fill_circle(
                        &mut pm,
                        tx + (seg_w + lw) * 0.5 + 5.0,
                        y + tab_bar_h * 0.5 - 3.5,
                        2.4,
                        with_alpha(accent, alpha),
                        scale,
                        clip,
                    );
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(tx, y, seg_w, tab_bar_h),
                        action: HitAction::SelectTab(*tab),
                    });
                }
            }
        }

        y += tab_bar_h + 8.0;

        // --- 3. Active Tab Body ---
        match state.hub_tab {
            HubTab::Controls => {
                self.render_hub_controls_tab(
                    state,
                    geom,
                    inner_x,
                    inner_w,
                    y,
                    slide_y,
                    alpha,
                    scale,
                    clip,
                    interactive,
                );
            }
            HubTab::Network => {
                self.render_hub_network_tab(
                    state,
                    inner_x,
                    inner_w,
                    y,
                    alpha,
                    scale,
                    clip,
                    interactive,
                );
            }
            HubTab::Calendar => {
                self.render_hub_calendar_tab(
                    state,
                    inner_x,
                    inner_w,
                    y,
                    alpha,
                    scale,
                    clip,
                    interactive,
                );
            }
            HubTab::Alerts => {
                self.render_hub_alerts_tab(
                    state,
                    inner_x,
                    inner_w,
                    y,
                    alpha,
                    scale,
                    clip,
                    interactive,
                );
            }
            HubTab::Settings => {
                self.render_hub_settings_tab(
                    state,
                    inner_x,
                    inner_w,
                    y,
                    alpha,
                    scale,
                    clip,
                    interactive,
                );
            }
        }
        hub_eye_anchor
    }

    #[allow(clippy::too_many_arguments)]
    fn render_hub_controls_tab(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        inner_x: f32,
        inner_w: f32,
        mut y: f32,
        slide_y: f32,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let accent_sec = state.colors.accent_secondary;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);
        let track_bg = Color::from_rgba(1.0, 1.0, 1.0, 0.11).unwrap();

        // 0. Quick tools row: Caffeine | Pomodoro | Clipboard | Power
        {
            let tile_h = 42.0;
            let gap = 6.0;
            let tile_w = ((inner_w - gap * 3.0) / 4.0).max(40.0);
            let caffeine_label = state
                .caffeine
                .map(|c| format!("Açık · {}", c.label()))
                .unwrap_or_else(|| "Kapalı".into());
            let timer_label = state
                .timer
                .as_ref()
                .map(|t| t.label())
                .unwrap_or_else(|| format!("{} dk", state.config.tools.pomodoro_minutes));
            let clip_label = format!("{} öğe", state.clipboard.len());
            let tiles = [
                (
                    crate::launcher::Glyph::Cup,
                    "Kafein",
                    caffeine_label,
                    HitAction::ToggleCaffeine,
                    state.caffeine.is_some(),
                ),
                (
                    crate::launcher::Glyph::Timer,
                    "Pomodoro",
                    timer_label,
                    HitAction::ToggleTimer,
                    state.timer.is_some(),
                ),
                (
                    crate::launcher::Glyph::Clipboard,
                    "Pano",
                    clip_label,
                    HitAction::OpenLauncherTab(crate::launcher::LauncherTab::Clipboard),
                    false,
                ),
                (
                    crate::launcher::Glyph::Power,
                    "Güç",
                    "Kilitle, kapat…".to_string(),
                    HitAction::OpenLauncherTab(crate::launcher::LauncherTab::Power),
                    false,
                ),
            ];
            for (i, (glyph, title, sub, action, on)) in tiles.into_iter().enumerate() {
                let tx = inner_x + i as f32 * (tile_w + gap);
                let hov = state.hovered_action == Some(action);
                let (bg, fg, fg2) = if on {
                    (
                        with_alpha(Color::from_rgba8(236, 237, 242, 255), alpha),
                        with_alpha(Color::from_rgba8(11, 12, 15, 255), alpha),
                        with_alpha(Color::from_rgba8(60, 62, 70, 255), alpha),
                    )
                } else {
                    (
                        with_alpha(Color::WHITE, if hov { 0.11 } else { 0.06 } * alpha),
                        primary,
                        secondary,
                    )
                };
                fill_rounded_rect(&mut pm, tx, y, tile_w, tile_h, 12.0, bg, scale, clip);
                crate::render::launcher::draw_glyph(
                    &mut pm,
                    glyph,
                    tx + 15.0,
                    y + tile_h * 0.5,
                    15.0,
                    fg,
                    scale,
                    clip,
                );
                let tw = (tile_w - 32.0).max(20.0);
                let st = TextStyle::semibold(&font, 11.0, fg).with_max_width(tw);
                self.text
                    .draw_text(&mut pm, title, tx + 28.0, y + 6.0, scale, &st, clip);
                let st2 = TextStyle::regular(&font, 9.5, fg2).with_max_width(tw);
                self.text
                    .draw_text(&mut pm, &sub, tx + 28.0, y + 22.0, scale, &st2, clip);
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(tx, y, tile_w, tile_h),
                        action,
                    });
                }
            }
            y += tile_h + 8.0;
        }

        // 1. MPRIS Media Card: album art, ambient glow, drag-to-seek scrubber
        if state.config.modules.media && state.media.active {
            let card_h = 84.0;
            let art = state.album_art.clone();
            fill_rounded_rect(
                &mut pm, inner_x, y, inner_w, card_h, 14.0, elevated, scale, clip,
            );
            // Ambient glow: the cover's dominant colour bleeds softly into the
            // card from behind the artwork (kept inside the card's rounded rect).
            if let Some(ref a) = art {
                fill_rounded_rect_glow(
                    &mut pm,
                    (inner_x, y, inner_w, card_h),
                    14.0,
                    (inner_x + 38.0, y + card_h * 0.5),
                    inner_w * 0.62,
                    card_h * 1.05,
                    with_alpha(a.dominant, 0.30 * alpha),
                    scale,
                    clip,
                );
            }

            let art_sz = 56.0;
            let art_x = inner_x + 10.0;
            let art_y = y + 9.0;
            if let Some(ref a) = art {
                draw_rgba_rounded(
                    &mut pm, &a.image, art_x, art_y, art_sz, 10.0, alpha, scale, clip,
                );
                stroke_rounded_rect(
                    &mut pm,
                    art_x + 0.5,
                    art_y + 0.5,
                    art_sz - 1.0,
                    art_sz - 1.0,
                    9.0,
                    1.0,
                    with_alpha(Color::WHITE, 0.10 * alpha),
                    scale,
                    clip,
                );
            } else {
                fill_rounded_rect(
                    &mut pm,
                    art_x,
                    art_y,
                    art_sz,
                    art_sz,
                    10.0,
                    with_alpha(accent, 0.12 * alpha),
                    scale,
                    clip,
                );
                draw_equalizer(
                    &mut pm,
                    art_x + art_sz * 0.5 - 9.0,
                    art_y + art_sz * 0.5,
                    state.eq_bar_levels(),
                    with_alpha(accent, alpha),
                    scale,
                    clip,
                );
            }

            let controls_w = 86.0;
            let text_x = art_x + art_sz + 11.0;
            let text_max_w = (inner_x + inner_w - controls_w - 10.0 - text_x).max(40.0);
            let title = if state.media.title.is_empty() {
                state.media.player_name.as_str()
            } else {
                state.media.title.as_str()
            };
            let title_style = TextStyle::semibold(&font, 13.0, primary).with_max_width(text_max_w);
            self.text
                .draw_text(&mut pm, title, text_x, y + 9.0, scale, &title_style, clip);
            let subtitle = if state.media.artist.is_empty() {
                state.media.player_name.as_str()
            } else {
                state.media.artist.as_str()
            };
            let sub_style = TextStyle::regular(&font, 11.0, secondary).with_max_width(text_max_w);
            self.text
                .draw_text(&mut pm, subtitle, text_x, y + 27.0, scale, &sub_style, clip);

            let btn_y = y + 10.0;
            let btn_size = 26.0;
            let btns_start = inner_x + inner_w - controls_w - 4.0;
            let buttons = [
                (btns_start, HitAction::MediaPrev),
                (btns_start + 29.0, HitAction::MediaPlayPause),
                (btns_start + 58.0, HitAction::MediaNext),
            ];
            for (bx, action) in buttons {
                let is_hov = state.hovered_action == Some(action);
                let bg = if action == HitAction::MediaPlayPause {
                    with_alpha(accent, if is_hov { 0.34 * alpha } else { 0.22 * alpha })
                } else if is_hov {
                    with_alpha(Color::WHITE, 0.12 * alpha)
                } else {
                    Color::TRANSPARENT
                };
                if bg.alpha() > 0.004 {
                    fill_rounded_rect(
                        &mut pm, bx, btn_y, btn_size, btn_size, 13.0, bg, scale, clip,
                    );
                }
                let cx = bx + btn_size * 0.5;
                let cy = btn_y + btn_size * 0.5;
                match action {
                    HitAction::MediaPrev => {
                        draw_icon_media_prev(&mut pm, cx, cy, 10.5, primary, scale, clip)
                    }
                    HitAction::MediaPlayPause => draw_icon_media_play_pause(
                        &mut pm,
                        cx,
                        cy,
                        11.0,
                        state.media.playing,
                        primary,
                        scale,
                        clip,
                    ),
                    HitAction::MediaNext => {
                        draw_icon_media_next(&mut pm, cx, cy, 10.5, primary, scale, clip)
                    }
                    _ => {}
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(bx, btn_y, btn_size, btn_size),
                        action,
                    });
                }
            }

            // Scrubber (drag to seek)
            let prog_x = text_x;
            let prog_w = (inner_x + inner_w - 12.0 - prog_x).max(40.0);
            let prog_y = y + card_h - 22.0;
            let dragging = state.seek_preview.is_some();
            let frac = state
                .seek_preview
                .unwrap_or_else(|| state.springs.media_progress.unit_clamped());
            fill_rounded_rect(
                &mut pm,
                prog_x,
                prog_y,
                prog_w,
                4.0,
                2.0,
                with_alpha(Color::WHITE, 0.12 * alpha),
                scale,
                clip,
            );
            if frac > 0.003 {
                fill_rounded_rect(
                    &mut pm,
                    prog_x,
                    prog_y,
                    (prog_w * frac).max(4.0),
                    4.0,
                    2.0,
                    with_alpha(primary, alpha),
                    scale,
                    clip,
                );
            }
            let seek_hov = matches!(state.hovered_action, Some(HitAction::MediaSeek { .. }));
            if state.media.length_us > 0 {
                let hx = prog_x + prog_w * frac;
                let r = if dragging {
                    7.0
                } else if seek_hov {
                    5.5
                } else {
                    4.5
                };
                if dragging {
                    fill_circle(
                        &mut pm,
                        hx,
                        prog_y + 2.0,
                        r + 4.0,
                        with_alpha(Color::WHITE, 0.14 * alpha),
                        scale,
                        clip,
                    );
                }
                fill_circle(
                    &mut pm,
                    hx,
                    prog_y + 2.0,
                    r,
                    with_alpha(Color::WHITE, alpha),
                    scale,
                    clip,
                );
                let len_s = state.media.length_us as f64 / 1e6;
                let pos_s = len_s * f64::from(frac);
                let fmt = |t: f64| {
                    let t = t.max(0.0) as u64;
                    format!("{}:{:02}", t / 60, t % 60)
                };
                let t_style = TextStyle::regular(&font, 9.5, secondary);
                self.text.draw_text(
                    &mut pm,
                    &fmt(pos_s),
                    prog_x,
                    prog_y + 6.0,
                    scale,
                    &t_style,
                    clip,
                );
                let rem = format!("-{}", fmt(len_s - pos_s));
                let rw = self.text.measure_width(&rem, &t_style);
                self.text.draw_text(
                    &mut pm,
                    &rem,
                    prog_x + prog_w - rw,
                    prog_y + 6.0,
                    scale,
                    &t_style,
                    clip,
                );
                if dragging {
                    let lbl = fmt(pos_s);
                    let bubble = TextStyle::semibold(
                        &font,
                        10.0,
                        with_alpha(Color::from_rgba8(11, 12, 15, 255), alpha),
                    );
                    let bw = self.text.measure_width(&lbl, &bubble) + 10.0;
                    let bx = (hx - bw * 0.5)
                        .clamp(prog_x - 4.0, (prog_x + prog_w - bw + 4.0).max(prog_x - 4.0));
                    fill_rounded_rect(
                        &mut pm,
                        bx,
                        prog_y - 22.0,
                        bw,
                        16.0,
                        6.0,
                        with_alpha(Color::from_rgba8(236, 237, 242, 255), alpha),
                        scale,
                        clip,
                    );
                    self.text.draw_text_centered_y(
                        &mut pm,
                        &lbl,
                        bx + 5.0,
                        prog_y - 22.0,
                        16.0,
                        scale,
                        &bubble,
                        clip,
                    );
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(prog_x - 6.0, prog_y - 8.0, prog_w + 12.0, 20.0),
                        action: HitAction::MediaSeek {
                            x: prog_x,
                            w: prog_w,
                        },
                    });
                }
            }

            y += card_h + 7.0;
        }

        // 2. Unified Monochrome Sliders Stack (Volume, Display, External Monitors, Keyboard)
        let row_h = 26.0;
        let icon_w = 23.0;
        let label_w = 88.0;
        let readout_w = 38.0;
        let slider_x = inner_x + icon_w + label_w;
        let slider_w = (inner_w - icon_w - label_w - readout_w - 8.0).max(60.0);

        if state.config.modules.audio && state.audio_available {
            let cy = y + row_h * 0.5;
            if state.hovered_action == Some(HitAction::AudioMute) {
                fill_rounded_rect(
                    &mut pm,
                    inner_x - 2.0,
                    y + 2.0,
                    22.0,
                    22.0,
                    6.0,
                    with_alpha(Color::WHITE, 0.12 * alpha),
                    scale,
                    clip,
                );
            }
            let spk_col = if state.audio_muted {
                with_alpha(state.colors.urgency_critical, alpha)
            } else {
                primary
            };
            draw_icon_speaker(
                &mut pm,
                inner_x + 9.0,
                cy,
                12.5,
                state.audio_muted,
                spk_col,
                scale,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(inner_x - 2.0, y + 2.0, 22.0, row_h - 4.0),
                    action: HitAction::AudioMute,
                });
            }

            let lbl_style = TextStyle::medium(&font, 11.5, secondary).with_max_width(label_w - 6.0);
            self.text.draw_text_centered_y(
                &mut pm,
                "Volume",
                inner_x + icon_w,
                y,
                row_h,
                scale,
                &lbl_style,
                clip,
            );

            let highlighted = matches!(state.hovered_action, Some(HitAction::AudioSlider { .. }))
                || matches!(state.drag_target, Some(DragTarget::Audio { .. }));
            draw_slider(
                &mut pm,
                slider_x,
                cy,
                slider_w,
                5.5,
                if state.audio_muted {
                    0.0
                } else {
                    state.springs.volume.unit_clamped()
                },
                if state.audio_muted {
                    state.colors.text_secondary
                } else {
                    accent
                },
                track_bg,
                highlighted,
                alpha,
                scale,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(slider_x - 4.0, y, slider_w + 8.0, row_h),
                    action: HitAction::AudioSlider {
                        x: slider_x,
                        w: slider_w,
                    },
                });
            }

            let val_text = if state.audio_muted {
                "Mute".to_string()
            } else {
                format!("{}%", state.audio_volume)
            };
            let val_style = TextStyle::medium(&font, 11.0, primary);
            let vw = self.text.measure_width(&val_text, &val_style);
            self.text.draw_text_centered_y(
                &mut pm,
                &val_text,
                inner_x + inner_w - vw,
                y,
                row_h,
                scale,
                &val_style,
                clip,
            );
            y += row_h + 2.0;

            // Compact Audio quick pills: [Mic On/Muted] + [Output: Speakers ⇄]
            let pill_h = 21.0;
            let half_w = (inner_w - 8.0) * 0.5;

            let mic_hov = state.hovered_action == Some(HitAction::AudioMicMute);
            let mic_bg = if state.audio_mic_muted {
                with_alpha(state.colors.urgency_critical, 0.18 * alpha)
            } else if mic_hov {
                with_alpha(Color::WHITE, 0.14 * alpha)
            } else {
                elevated
            };
            fill_rounded_rect(
                &mut pm, inner_x, y, half_w, pill_h, 7.0, mic_bg, scale, clip,
            );
            let mic_col = if state.audio_mic_muted {
                with_alpha(state.colors.urgency_critical, alpha)
            } else {
                primary
            };
            draw_icon_mic(
                &mut pm,
                inner_x + 14.0,
                y + pill_h * 0.5,
                11.0,
                state.audio_mic_muted,
                mic_col,
                scale,
                clip,
            );
            let mic_txt = if state.audio_mic_muted {
                "Mic Muted"
            } else {
                "Mic Active"
            };
            let p_style = TextStyle::medium(
                &font,
                10.5,
                if state.audio_mic_muted {
                    mic_col
                } else {
                    secondary
                },
            );
            self.text.draw_text_centered_y(
                &mut pm,
                mic_txt,
                inner_x + 26.0,
                y,
                pill_h,
                scale,
                &p_style,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(inner_x, y, half_w, pill_h),
                    action: HitAction::AudioMicMute,
                });
            }

            let sink_x = inner_x + half_w + 8.0;
            let sink_hov = state.hovered_action == Some(HitAction::AudioCycleSink);
            fill_rounded_rect(
                &mut pm,
                sink_x,
                y,
                half_w,
                pill_h,
                7.0,
                if sink_hov {
                    with_alpha(Color::WHITE, 0.14 * alpha)
                } else {
                    elevated
                },
                scale,
                clip,
            );
            draw_icon_speaker(
                &mut pm,
                sink_x + 14.0,
                y + pill_h * 0.5,
                10.5,
                false,
                primary,
                scale,
                clip,
            );
            let sink_txt = format!("Output: {}", state.audio_sink_label);
            let s_style = TextStyle::medium(&font, 10.5, secondary).with_max_width(half_w - 32.0);
            self.text.draw_text_centered_y(
                &mut pm,
                &sink_txt,
                sink_x + 26.0,
                y,
                pill_h,
                scale,
                &s_style,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(sink_x, y, half_w, pill_h),
                    action: HitAction::AudioCycleSink,
                });
            }

            y += pill_h + 6.0;
        }

        // Internal Display Brightness (unified accent)
        if state.config.brightness.enable_internal {
            if let Some(internal) = state.internal_backlight.clone() {
                let cy = y + row_h * 0.5;
                draw_icon_sun(&mut pm, inner_x + 9.0, cy, 12.5, primary, scale, clip);
                let lbl_style =
                    TextStyle::medium(&font, 11.5, secondary).with_max_width(label_w - 6.0);
                self.text.draw_text_centered_y(
                    &mut pm,
                    "Display",
                    inner_x + icon_w,
                    y,
                    row_h,
                    scale,
                    &lbl_style,
                    clip,
                );
                let highlighted = matches!(
                    state.hovered_action,
                    Some(HitAction::InternalBrightnessSlider { .. })
                ) || matches!(
                    state.drag_target,
                    Some(DragTarget::InternalBrightness { .. })
                );
                draw_slider(
                    &mut pm,
                    slider_x,
                    cy,
                    slider_w,
                    5.5,
                    state.springs.internal_brightness.unit_clamped(),
                    accent,
                    track_bg,
                    highlighted,
                    alpha,
                    scale,
                    clip,
                );
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(slider_x - 4.0, y, slider_w + 8.0, row_h),
                        action: HitAction::InternalBrightnessSlider {
                            x: slider_x,
                            w: slider_w,
                        },
                    });
                }
                let val_text = format!("{}%", internal.percent);
                let val_style = TextStyle::medium(&font, 11.0, primary);
                let vw = self.text.measure_width(&val_text, &val_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &val_text,
                    inner_x + inner_w - vw,
                    y,
                    row_h,
                    scale,
                    &val_style,
                    clip,
                );
                y += row_h + 2.0;
            }
        }

        // External DDC/CI Monitors (unified accent)
        if state.config.brightness.enable_ddcutil {
            let displays = state.external_displays.clone();
            for disp in displays.iter().take(3) {
                let cy = y + row_h * 0.5;
                draw_icon_monitor(&mut pm, inner_x + 9.0, cy, 12.5, primary, scale, clip);
                let lbl_style =
                    TextStyle::medium(&font, 11.5, secondary).with_max_width(label_w - 6.0);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &disp.name,
                    inner_x + icon_w,
                    y,
                    row_h,
                    scale,
                    &lbl_style,
                    clip,
                );
                let highlighted = matches!(
                    state.hovered_action,
                    Some(HitAction::ExternalBrightnessSlider { bus, .. }) if bus == disp.bus
                ) || matches!(
                    state.drag_target,
                    Some(DragTarget::ExternalBrightness { bus, .. }) if bus == disp.bus
                );
                let val = state.springs.external_value(disp.bus, disp.brightness);
                draw_slider(
                    &mut pm,
                    slider_x,
                    cy,
                    slider_w,
                    5.5,
                    val,
                    accent,
                    track_bg,
                    highlighted,
                    alpha,
                    scale,
                    clip,
                );
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(slider_x - 4.0, y, slider_w + 8.0, row_h),
                        action: HitAction::ExternalBrightnessSlider {
                            bus: disp.bus,
                            x: slider_x,
                            w: slider_w,
                        },
                    });
                }
                let val_text = format!("{}%", disp.brightness);
                let val_style = TextStyle::medium(&font, 11.0, primary);
                let vw = self.text.measure_width(&val_text, &val_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &val_text,
                    inner_x + inner_w - vw,
                    y,
                    row_h,
                    scale,
                    &val_style,
                    clip,
                );
                y += row_h + 2.0;
            }
        }

        // Keyboard Backlight (unified accent)
        if state.config.brightness.enable_kbd_backlight {
            if let Some(kbd) = state.kbd_backlight {
                let cy = y + row_h * 0.5;
                draw_icon_kbd_light(&mut pm, inner_x + 9.0, cy, 12.5, primary, scale, clip);
                let lbl_style =
                    TextStyle::medium(&font, 11.5, secondary).with_max_width(label_w - 6.0);
                self.text.draw_text_centered_y(
                    &mut pm,
                    "Keyboard",
                    inner_x + icon_w,
                    y,
                    row_h,
                    scale,
                    &lbl_style,
                    clip,
                );
                if kbd.is_discrete() {
                    let off_w = 28.0;
                    let off_hov =
                        state.hovered_action == Some(HitAction::KbdBacklightLevel { level: 0 });
                    let off_bg = if kbd.level == 0 {
                        with_alpha(accent, 0.24 * alpha)
                    } else if off_hov {
                        with_alpha(Color::WHITE, 0.14 * alpha)
                    } else {
                        with_alpha(track_bg, alpha)
                    };
                    fill_rounded_rect(
                        &mut pm,
                        slider_x,
                        cy - 8.0,
                        off_w,
                        16.0,
                        5.0,
                        off_bg,
                        scale,
                        clip,
                    );
                    let off_style = TextStyle::medium(
                        &font,
                        10.0,
                        if kbd.level == 0 { primary } else { secondary },
                    );
                    let ow = self.text.measure_width("Off", &off_style);
                    self.text.draw_text_centered_y(
                        &mut pm,
                        "Off",
                        slider_x + (off_w - ow) * 0.5,
                        cy - 8.0,
                        16.0,
                        scale,
                        &off_style,
                        clip,
                    );
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(slider_x, y + 2.0, off_w, row_h - 4.0),
                            action: HitAction::KbdBacklightLevel { level: 0 },
                        });
                    }

                    let blocks_x = slider_x + off_w + 6.0;
                    let blocks_w = (slider_w - off_w - 6.0).max(32.0);
                    let hovered_lvl = match state.hovered_action {
                        Some(HitAction::KbdBacklightLevel { level }) if level > 0 => Some(level),
                        _ => None,
                    };
                    draw_discrete_blocks(
                        &mut pm,
                        blocks_x,
                        cy,
                        blocks_w,
                        9.0,
                        kbd.level,
                        kbd.max,
                        accent,
                        track_bg,
                        hovered_lvl,
                        alpha,
                        scale,
                        clip,
                    );
                    if interactive {
                        let count = kbd.max.clamp(1, 10);
                        let gap = 5.0;
                        let seg_w = ((blocks_w - gap * (count - 1) as f32) / count as f32).max(6.0);
                        for lvl in 1..=count {
                            let sx = blocks_x + (lvl - 1) as f32 * (seg_w + gap);
                            state.hit_regions.push(HitRegion {
                                rect: RectF::new(sx - 2.0, y + 2.0, seg_w + 4.0, row_h - 4.0),
                                action: HitAction::KbdBacklightLevel { level: lvl },
                            });
                        }
                    }
                } else {
                    let highlighted =
                        matches!(
                            state.hovered_action,
                            Some(HitAction::KbdBacklightSlider { .. })
                        ) || matches!(state.drag_target, Some(DragTarget::KbdBacklight { .. }));
                    draw_slider(
                        &mut pm,
                        slider_x,
                        cy,
                        slider_w,
                        5.5,
                        state.springs.kbd_backlight.unit_clamped(),
                        accent,
                        track_bg,
                        highlighted,
                        alpha,
                        scale,
                        clip,
                    );
                    if interactive {
                        state.hit_regions.push(HitRegion {
                            rect: RectF::new(slider_x - 4.0, y, slider_w + 8.0, row_h),
                            action: HitAction::KbdBacklightSlider {
                                x: slider_x,
                                w: slider_w,
                            },
                        });
                    }
                }
                let val_text = if kbd.level == 0 {
                    "Off".to_string()
                } else if kbd.is_discrete() {
                    format!("{}/{}", kbd.level, kbd.max)
                } else {
                    format!("{}%", (kbd.normalized() * 100.0).round() as u8)
                };
                let val_style = TextStyle::medium(&font, 11.0, primary);
                let vw = self.text.measure_width(&val_text, &val_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &val_text,
                    inner_x + inner_w - vw,
                    y,
                    row_h,
                    scale,
                    &val_style,
                    clip,
                );
                y += row_h + 4.0;
            }
        }

        // 3. System Telemetry & Network Speed Strip (CPU | RAM | NET — sampled ONLY while Hub open!)
        if state.config.modules.telemetry || state.config.modules.network {
            y += 2.0;
            let card_h = 36.0;
            let gap = 7.0;
            let col_w = (inner_w - gap * 2.0) / 3.0;

            // CPU mini-card
            fill_rounded_rect(
                &mut pm, inner_x, y, col_w, card_h, 8.5, elevated, scale, clip,
            );
            let k_style = TextStyle::medium(&font, 10.0, secondary);
            let v_style = TextStyle::semibold(&font, 11.0, primary);
            self.text.draw_text(
                &mut pm,
                "CPU",
                inner_x + 9.0,
                y + 6.0,
                scale,
                &k_style,
                clip,
            );
            let cpu_txt = format!("{:.0}%", state.telemetry.cpu_percent);
            let cw = self.text.measure_width(&cpu_txt, &v_style);
            self.text.draw_text(
                &mut pm,
                &cpu_txt,
                inner_x + col_w - cw - 9.0,
                y + 5.5,
                scale,
                &v_style,
                clip,
            );
            fill_rounded_rect(
                &mut pm,
                inner_x + 9.0,
                y + card_h - 9.0,
                col_w - 18.0,
                3.0,
                1.5,
                with_alpha(track_bg, alpha),
                scale,
                clip,
            );
            let cpu_frac = (state.telemetry.cpu_percent / 100.0).clamp(0.0, 1.0);
            if cpu_frac > 0.01 {
                fill_rounded_rect(
                    &mut pm,
                    inner_x + 9.0,
                    y + card_h - 9.0,
                    ((col_w - 18.0) * cpu_frac).max(3.0),
                    3.0,
                    1.5,
                    with_alpha(accent, 0.85 * alpha),
                    scale,
                    clip,
                );
            }

            // RAM mini-card
            let ram_x = inner_x + col_w + gap;
            fill_rounded_rect(&mut pm, ram_x, y, col_w, card_h, 8.5, elevated, scale, clip);
            self.text
                .draw_text(&mut pm, "RAM", ram_x + 9.0, y + 6.0, scale, &k_style, clip);
            let ram_txt = if state.telemetry.ram_total_gib > 0.0 {
                format!(
                    "{:.1}/{:.0}G",
                    state.telemetry.ram_used_gib, state.telemetry.ram_total_gib
                )
            } else {
                "—".into()
            };
            let rw = self.text.measure_width(&ram_txt, &v_style);
            self.text.draw_text(
                &mut pm,
                &ram_txt,
                ram_x + col_w - rw - 9.0,
                y + 5.5,
                scale,
                &v_style,
                clip,
            );
            fill_rounded_rect(
                &mut pm,
                ram_x + 9.0,
                y + card_h - 9.0,
                col_w - 18.0,
                3.0,
                1.5,
                with_alpha(track_bg, alpha),
                scale,
                clip,
            );
            let ram_frac = (state.telemetry.ram_percent / 100.0).clamp(0.0, 1.0);
            if ram_frac > 0.01 {
                fill_rounded_rect(
                    &mut pm,
                    ram_x + 9.0,
                    y + card_h - 9.0,
                    ((col_w - 18.0) * ram_frac).max(3.0),
                    3.0,
                    1.5,
                    with_alpha(accent_sec, 0.9 * alpha),
                    scale,
                    clip,
                );
            }

            // NET Speed + Active Connection mini-card (clicking jumps to Network tab!)
            let net_x = ram_x + col_w + gap;
            let net_hov = state.hovered_action == Some(HitAction::SelectTab(HubTab::Network));
            fill_rounded_rect(
                &mut pm,
                net_x,
                y,
                col_w,
                card_h,
                8.5,
                if net_hov {
                    with_alpha(Color::WHITE, 0.14 * alpha)
                } else {
                    elevated
                },
                scale,
                clip,
            );
            if state.network.is_wifi {
                draw_icon_wifi(
                    &mut pm,
                    net_x + 13.0,
                    y + 11.0,
                    10.5,
                    state.network.signal,
                    state.network.connected,
                    primary,
                    scale,
                    clip,
                );
            } else {
                draw_icon_ethernet(&mut pm, net_x + 13.0, y + 11.0, 10.5, primary, scale, clip);
            }
            let net_name = if state.network.connected && !state.network.active_name.is_empty() {
                state.network.active_name.as_str()
            } else if state.network.connected {
                "Online"
            } else {
                "Offline"
            };
            let n_lbl = TextStyle::medium(&font, 10.0, primary).with_max_width(col_w - 28.0);
            self.text.draw_text(
                &mut pm,
                net_name,
                net_x + 23.0,
                y + 5.5,
                scale,
                &n_lbl,
                clip,
            );

            let speed_txt = format!(
                "↓{}  ↑{}",
                format_net_speed(state.telemetry.net_rx_bps),
                format_net_speed(state.telemetry.net_tx_bps)
            );
            let sp_style = TextStyle::regular(&font, 9.8, secondary).with_max_width(col_w - 16.0);
            self.text.draw_text(
                &mut pm,
                &speed_txt,
                net_x + 9.0,
                y + 20.0,
                scale,
                &sp_style,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(net_x, y, col_w, card_h),
                    action: HitAction::SelectTab(HubTab::Network),
                });
            }

            y += card_h + 6.0;
        }

        // 3b. Native System Tray Strip (shown whenever SNI tray items are present)
        if state.config.modules.tray && !state.tray_items.is_empty() {
            let strip_h = 26.0;
            fill_rounded_rect(
                &mut pm, inner_x, y, inner_w, strip_h, 8.5, elevated, scale, clip,
            );
            let lbl_style = TextStyle::medium(&font, 10.0, secondary);
            self.text.draw_text_centered_y(
                &mut pm,
                "Tray",
                inner_x + 9.0,
                y,
                strip_h,
                scale,
                &lbl_style,
                clip,
            );

            let mut tx = inner_x + 42.0;
            let btn_sz = 20.0;
            let icon_sz = 15.0;
            let max_x = inner_x + inner_w - btn_sz - 6.0;
            for (idx, item) in state.tray_items.iter().enumerate() {
                if tx > max_x {
                    break;
                }
                let by = y + (strip_h - btn_sz) * 0.5;
                let hov = state.hovered_action == Some(HitAction::TrayItem(idx));
                if hov {
                    fill_rounded_rect(
                        &mut pm,
                        tx,
                        by,
                        btn_sz,
                        btn_sz,
                        6.0,
                        with_alpha(Color::WHITE, 0.14 * alpha),
                        scale,
                        clip,
                    );
                }
                let ix = tx + (btn_sz - icon_sz) * 0.5;
                let iy = by + (btn_sz - icon_sz) * 0.5;
                if let Some(ref icon) = item.icon {
                    draw_tray_icon_rgba(&mut pm, icon, ix, iy, icon_sz, alpha, scale, clip);
                } else {
                    fill_rounded_rect(
                        &mut pm,
                        ix,
                        iy,
                        icon_sz,
                        icon_sz,
                        4.0,
                        with_alpha(accent, 0.14 * alpha),
                        scale,
                        clip,
                    );
                    let initial = item
                        .display_label()
                        .chars()
                        .next()
                        .unwrap_or('•')
                        .to_ascii_uppercase()
                        .to_string();
                    let st = TextStyle::semibold(&font, 9.0, primary);
                    let iw = self.text.measure_width(&initial, &st);
                    self.text.draw_text_centered_y(
                        &mut pm,
                        &initial,
                        ix + (icon_sz - iw) * 0.5,
                        iy,
                        icon_sz,
                        scale,
                        &st,
                        clip,
                    );
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(tx, y, btn_sz, strip_h),
                        action: HitAction::TrayItem(idx),
                    });
                }
                tx += btn_sz + 5.0;
            }
            y += strip_h + 6.0;
        }

        // 4. Clean Quick Info Footer (Full Date · Active Window / Hovered Tray | Battery)
        let footer_y = (geom.height - 25.0 + slide_y).max(y + 2.0);
        fill_rounded_rect(
            &mut pm,
            inner_x,
            footer_y - 4.0,
            inner_w,
            1.0,
            0.5,
            with_alpha(Color::WHITE, 0.07 * alpha),
            scale,
            clip,
        );

        let mut right_used = 0.0_f32;
        if state.config.modules.battery && state.battery.present {
            let bat_txt = format!("{}%", state.battery.percent);
            let bat_style = TextStyle::medium(&font, 10.5, secondary);
            let bw = self.text.measure_width(&bat_txt, &bat_style);
            let bx = inner_x + inner_w - bw;
            self.text.draw_text_centered_y(
                &mut pm, &bat_txt, bx, footer_y, 18.0, scale, &bat_style, clip,
            );
            draw_icon_battery(
                &mut pm,
                bx - 12.0,
                footer_y + 9.0,
                10.0,
                state.battery.percent,
                if state.show_low_battery_pill() {
                    with_alpha(state.colors.urgency_critical, alpha)
                } else {
                    secondary
                },
                scale,
                clip,
            );
            right_used = bw + 26.0;
        }

        let hovered_tray_label = match state.hovered_action {
            Some(HitAction::TrayItem(idx)) => state
                .tray_items
                .get(idx)
                .map(|t| format!("Tray  ·  {}", t.display_label())),
            _ => None,
        };
        let left_footer = if let Some(tray_lbl) = hovered_tray_label {
            tray_lbl
        } else if state.active_window.is_empty() {
            state.date_text.clone()
        } else {
            format!("{}  ·  {}", state.date_text, state.active_window)
        };
        let footer_style = TextStyle::regular(&font, 10.5, secondary)
            .with_max_width((inner_w - right_used - 8.0).max(60.0));
        self.text.draw_text_centered_y(
            &mut pm,
            &left_footer,
            inner_x,
            footer_y,
            18.0,
            scale,
            &footer_style,
            clip,
        );
    }

    /// Render Hub Tab 2: Network & Connectivity (Live speed, IP, Wi-Fi/Bluetooth toggles, Wi-Fi list).
    #[allow(clippy::too_many_arguments)]
    fn render_hub_network_tab(
        &mut self,
        state: &mut NotchState,
        inner_x: f32,
        inner_w: f32,
        mut y: f32,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);

        // 1. Active Connection & Live Speed Card
        let card_h = 50.0;
        fill_rounded_rect(
            &mut pm, inner_x, y, inner_w, card_h, 11.0, elevated, scale, clip,
        );

        if state.network.is_wifi {
            draw_icon_wifi(
                &mut pm,
                inner_x + 20.0,
                y + 25.0,
                16.0,
                state.network.signal,
                state.network.connected,
                with_alpha(accent, alpha),
                scale,
                clip,
            );
        } else {
            draw_icon_ethernet(
                &mut pm,
                inner_x + 20.0,
                y + 25.0,
                16.0,
                with_alpha(accent, alpha),
                scale,
                clip,
            );
        }

        let title = if state.network.connected && !state.network.active_name.is_empty() {
            state.network.active_name.clone()
        } else if state.network.connected {
            "Connected".into()
        } else {
            "Disconnected".into()
        };
        let t_style = TextStyle::semibold(&font, 12.5, primary).with_max_width(inner_w * 0.48);
        self.text.draw_text(
            &mut pm,
            &title,
            inner_x + 38.0,
            y + 8.0,
            scale,
            &t_style,
            clip,
        );

        let sub = if !state.network.ip_addr.is_empty() {
            if !state.network.device.is_empty() {
                format!("{}  ·  {}", state.network.device, state.network.ip_addr)
            } else {
                state.network.ip_addr.clone()
            }
        } else if state.network.wifi_enabled {
            "Ready to connect".into()
        } else {
            "Wi-Fi radio off".into()
        };
        let sub_style = TextStyle::regular(&font, 10.5, secondary).with_max_width(inner_w * 0.52);
        self.text.draw_text(
            &mut pm,
            &sub,
            inner_x + 38.0,
            y + 26.0,
            scale,
            &sub_style,
            clip,
        );

        // Live throughput on right side of card
        let rx_str = format!("↓ {}/s", format_net_speed(state.telemetry.net_rx_bps));
        let tx_str = format!("↑ {}/s", format_net_speed(state.telemetry.net_tx_bps));
        let spd_p = TextStyle::semibold(&font, 11.0, primary);
        let spd_s = TextStyle::regular(&font, 10.5, secondary);
        let rx_w = self.text.measure_width(&rx_str, &spd_p);
        let tx_w = self.text.measure_width(&tx_str, &spd_s);
        self.text.draw_text(
            &mut pm,
            &rx_str,
            inner_x + inner_w - rx_w - 12.0,
            y + 9.0,
            scale,
            &spd_p,
            clip,
        );
        self.text.draw_text(
            &mut pm,
            &tx_str,
            inner_x + inner_w - tx_w - 12.0,
            y + 26.0,
            scale,
            &spd_s,
            clip,
        );

        y += card_h + 8.0;

        // 2. Quick Toggles Row: [Wi-Fi] [Bluetooth] [Rescan]
        let btn_h = 24.0;
        let gap = 7.0;
        let btn_w = (inner_w - gap * 2.0) / 3.0;

        let toggles = [
            (
                0,
                if state.network.wifi_enabled {
                    "Wi-Fi: On"
                } else {
                    "Wi-Fi: Off"
                },
                state.network.wifi_enabled,
                HitAction::WifiToggle,
            ),
            (
                1,
                if state.network.bluetooth_enabled {
                    "Bluetooth: On"
                } else {
                    "Bluetooth: Off"
                },
                state.network.bluetooth_enabled,
                HitAction::BluetoothToggle,
            ),
            (2, "Rescan Wi-Fi", false, HitAction::WifiRescan),
        ];

        for (i, label, on, action) in toggles {
            let bx = inner_x + i as f32 * (btn_w + gap);
            let hov = state.hovered_action == Some(action);
            let bg = if on {
                with_alpha(accent, 0.22 * alpha)
            } else if hov {
                with_alpha(Color::WHITE, 0.14 * alpha)
            } else {
                elevated
            };
            fill_rounded_rect(&mut pm, bx, y, btn_w, btn_h, 7.5, bg, scale, clip);
            if i == 1 {
                draw_icon_bluetooth(
                    &mut pm,
                    bx + 13.0,
                    y + btn_h * 0.5,
                    11.0,
                    if on {
                        with_alpha(accent, alpha)
                    } else {
                        secondary
                    },
                    scale,
                    clip,
                );
            }
            let l_style = TextStyle::medium(&font, 10.5, if on { primary } else { secondary });
            let lw = self.text.measure_width(label, &l_style);
            let text_x = if i == 1 {
                bx + 22.0
            } else {
                bx + (btn_w - lw) * 0.5
            };
            self.text
                .draw_text_centered_y(&mut pm, label, text_x, y, btn_h, scale, &l_style, clip);
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(bx, y, btn_w, btn_h),
                    action,
                });
            }
        }

        y += btn_h + 8.0;

        // 3. Available Wi-Fi Networks List (clickable connect / disconnect)
        let row_h = 24.0;
        if state.network.wifi_networks.is_empty() {
            fill_rounded_rect(
                &mut pm,
                inner_x,
                y,
                inner_w,
                row_h + 4.0,
                8.0,
                elevated,
                scale,
                clip,
            );
            let msg = if !state.network.nmcli_available {
                "NetworkManager (nmcli) not detected"
            } else if !state.network.wifi_enabled {
                "Turn on Wi-Fi to browse networks"
            } else {
                "No networks cached — click Rescan Wi-Fi"
            };
            let m_style = TextStyle::regular(&font, 10.5, secondary);
            self.text.draw_text_centered_y(
                &mut pm,
                msg,
                inner_x + 12.0,
                y,
                row_h + 4.0,
                scale,
                &m_style,
                clip,
            );
        } else {
            let nets = state.network.wifi_networks.clone();
            for (idx, net) in nets.iter().take(5).enumerate() {
                let hov = state.hovered_action == Some(HitAction::WifiConnect(idx));
                let bg = if net.in_use {
                    with_alpha(accent, 0.16 * alpha)
                } else if hov {
                    with_alpha(Color::WHITE, 0.11 * alpha)
                } else {
                    with_alpha(Color::WHITE, 0.045 * alpha)
                };
                fill_rounded_rect(&mut pm, inner_x, y, inner_w, row_h, 7.0, bg, scale, clip);

                draw_icon_wifi(
                    &mut pm,
                    inner_x + 14.0,
                    y + row_h * 0.5,
                    11.5,
                    net.signal,
                    true,
                    if net.in_use {
                        with_alpha(accent, alpha)
                    } else {
                        secondary
                    },
                    scale,
                    clip,
                );

                let ssid_style =
                    TextStyle::medium(&font, 11.0, if net.in_use { primary } else { secondary })
                        .with_max_width(inner_w - 110.0);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &net.ssid,
                    inner_x + 28.0,
                    y,
                    row_h,
                    scale,
                    &ssid_style,
                    clip,
                );

                let right_txt = if net.in_use {
                    "Connected".to_string()
                } else {
                    format!("{}%", net.signal)
                };
                let r_style = TextStyle::regular(
                    &font,
                    10.0,
                    if net.in_use {
                        with_alpha(accent, alpha)
                    } else {
                        secondary
                    },
                );
                let rw = self.text.measure_width(&right_txt, &r_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &right_txt,
                    inner_x + inner_w - rw - 10.0,
                    y,
                    row_h,
                    scale,
                    &r_style,
                    clip,
                );
                if net.secured {
                    draw_icon_lock(
                        &mut pm,
                        inner_x + inner_w - rw - 20.0,
                        y + row_h * 0.5,
                        8.5,
                        secondary,
                        scale,
                        clip,
                    );
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(inner_x, y, inner_w, row_h),
                        action: HitAction::WifiConnect(idx),
                    });
                }
                y += row_h + 2.5;
            }
        }
    }

    /// Render Hub Tab: Monday-first monthly Calendar with month navigation.
    #[allow(clippy::too_many_arguments)]
    fn render_hub_calendar_tab(
        &mut self,
        state: &mut NotchState,
        inner_x: f32,
        inner_w: f32,
        mut y: f32,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);

        let today = Local::now().date_naive();
        let year = state.calendar_year;
        let month = state.calendar_month.clamp(1, 12);
        let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or(today);

        // 1. Month header (title + subtitle) with ‹ Today › navigation pills
        let title = first.format("%B %Y").to_string();
        let title_style = TextStyle::semibold(&font, 14.0, primary).with_max_width(inner_w * 0.6);
        self.text.draw_text(
            &mut pm,
            &title,
            inner_x + 2.0,
            y - 1.0,
            scale,
            &title_style,
            clip,
        );
        let subtitle = format!(
            "{}  ·  W{:02}",
            today.format("%a, %b %-d"),
            today.iso_week().week()
        );
        let sub_style = TextStyle::regular(&font, 10.5, secondary);
        self.text.draw_text(
            &mut pm,
            &subtitle,
            inner_x + 2.0,
            y + 17.0,
            scale,
            &sub_style,
            clip,
        );

        let btn_h = 22.0;
        let btn_y = y + 5.0;
        let arrow_w = 24.0;
        let today_w = 52.0;
        let next_x = inner_x + inner_w - arrow_w;
        let today_x = next_x - 5.0 - today_w;
        let prev_x = today_x - 5.0 - arrow_w;
        let viewing_current = year == today.year() && month == today.month();
        let buttons = [
            (prev_x, arrow_w, "‹", HitAction::CalendarPrevMonth, false),
            (
                today_x,
                today_w,
                "Today",
                HitAction::CalendarToday,
                viewing_current,
            ),
            (next_x, arrow_w, "›", HitAction::CalendarNextMonth, false),
        ];
        for (bx, bw, label, action, active) in buttons {
            let hovered = state.hovered_action == Some(action);
            draw_pill_button(
                &mut self.text,
                &mut pm,
                &font,
                RectF::new(bx, btn_y, bw, btn_h),
                label,
                if label == "Today" { 10.5 } else { 13.0 },
                hovered,
                active,
                state.colors.text_primary,
                state.colors.text_secondary,
                accent,
                alpha,
                scale,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(bx, btn_y, bw, btn_h),
                    action,
                });
            }
        }

        y += 36.0;

        // 2. Elevated calendar card: weekday row + 6x7 day grid
        let card_pad = 8.0;
        let wd_h = 20.0;
        let row_h = 22.0;
        let card_h = card_pad * 2.0 + wd_h + row_h * 6.0;
        fill_rounded_rect(
            &mut pm, inner_x, y, inner_w, card_h, 11.0, elevated, scale, clip,
        );

        let cell_w = (inner_w - card_pad * 2.0) / 7.0;
        let grid_x = inner_x + card_pad;
        let weekdays = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
        for (i, wd) in weekdays.iter().enumerate() {
            let weekend = i >= 5;
            let col = with_alpha(
                state.colors.text_secondary,
                if weekend { 0.62 * alpha } else { 0.9 * alpha },
            );
            let st = TextStyle::medium(&font, 10.0, col);
            let w = self.text.measure_width(wd, &st);
            self.text.draw_text_centered_y(
                &mut pm,
                wd,
                grid_x + i as f32 * cell_w + (cell_w - w) * 0.5,
                y + card_pad,
                wd_h,
                scale,
                &st,
                clip,
            );
        }
        // Subtle hairline under weekday header
        fill_rounded_rect(
            &mut pm,
            grid_x + 4.0,
            y + card_pad + wd_h - 1.0,
            inner_w - card_pad * 2.0 - 8.0,
            0.8,
            0.4,
            with_alpha(Color::WHITE, 0.07 * alpha),
            scale,
            clip,
        );

        let offset = first.weekday().num_days_from_monday() as i64;
        let grid_start = first - chrono::Duration::days(offset);
        let grid_y = y + card_pad + wd_h;
        for idx in 0..42i64 {
            let day = grid_start + chrono::Duration::days(idx);
            let row = (idx / 7) as f32;
            let colm = (idx % 7) as usize;
            let cx = grid_x + colm as f32 * cell_w;
            let cy = grid_y + row * row_h;
            let in_month = day.month() == month && day.year() == first.year();
            let is_today = day == today;
            let label = day.day().to_string();

            let text_col = if is_today {
                with_alpha(Color::from_rgba8(11, 13, 18, 255), alpha)
            } else if !in_month {
                with_alpha(state.colors.text_secondary, 0.28 * alpha)
            } else if colm >= 5 {
                with_alpha(state.colors.text_primary, 0.66 * alpha)
            } else {
                primary
            };

            if is_today {
                let pill_w = (cell_w - 8.0).clamp(18.0, 30.0);
                fill_rounded_rect(
                    &mut pm,
                    cx + (cell_w - pill_w) * 0.5,
                    cy + 2.0,
                    pill_w,
                    row_h - 4.0,
                    (row_h - 4.0) * 0.5,
                    with_alpha(accent, alpha),
                    scale,
                    clip,
                );
            }
            let st = if is_today {
                TextStyle::semibold(&font, 11.0, text_col)
            } else {
                TextStyle::regular(&font, 11.0, text_col)
            };
            let w = self.text.measure_width(&label, &st);
            self.text.draw_text_centered_y(
                &mut pm,
                &label,
                cx + (cell_w - w) * 0.5,
                cy,
                row_h,
                scale,
                &st,
                clip,
            );
        }
    }

    /// Render Hub Tab: Notification history (`Alerts`) with paging and per-item dismiss.
    #[allow(clippy::too_many_arguments)]
    fn render_hub_alerts_tab(
        &mut self,
        state: &mut NotchState,
        inner_x: f32,
        inner_w: f32,
        mut y: f32,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);

        let total = state.notification_history.len();
        let pages = state.history_page_count();
        let page = state.notif_history_page.min(pages - 1);

        // 1. Action bar: title + count | ‹ page › | Clear All
        let bar_h = 22.0;
        let title_style = TextStyle::semibold(&font, 12.5, primary);
        let tw = self.text.draw_text_centered_y(
            &mut pm,
            "Notifications",
            inner_x + 2.0,
            y,
            bar_h,
            scale,
            &title_style,
            clip,
        );
        let count_style = TextStyle::regular(&font, 11.0, secondary);
        self.text.draw_text_centered_y(
            &mut pm,
            &total.to_string(),
            inner_x + 2.0 + tw + 7.0,
            y,
            bar_h,
            scale,
            &count_style,
            clip,
        );

        let clear_w = 64.0;
        let arrow_w = 22.0;
        let clear_x = inner_x + inner_w - clear_w;
        let mut buttons: Vec<(f32, f32, &str, HitAction)> = Vec::with_capacity(3);
        let right = clear_x - 8.0;
        if pages > 1 {
            let next_x = right - arrow_w;
            let page_txt = format!("{}/{}", page + 1, pages);
            let pg_style = TextStyle::regular(&font, 10.5, secondary);
            let pw = self.text.measure_width(&page_txt, &pg_style);
            let page_x = next_x - 6.0 - pw;
            let prev_x = page_x - 6.0 - arrow_w;
            self.text
                .draw_text_centered_y(&mut pm, &page_txt, page_x, y, bar_h, scale, &pg_style, clip);
            buttons.push((prev_x, arrow_w, "‹", HitAction::HistoryPrevPage));
            buttons.push((next_x, arrow_w, "›", HitAction::HistoryNextPage));
        }
        if total > 0 {
            buttons.push((clear_x, clear_w, "Clear All", HitAction::HistoryClearAll));
        }
        for (bx, bw, label, action) in buttons {
            let hovered = state.hovered_action == Some(action);
            let disabled = (action == HitAction::HistoryPrevPage && page == 0)
                || (action == HitAction::HistoryNextPage && page + 1 >= pages);
            draw_pill_button(
                &mut self.text,
                &mut pm,
                &font,
                RectF::new(bx, y, bw, bar_h),
                label,
                if bw > 30.0 { 10.5 } else { 13.0 },
                hovered && !disabled,
                false,
                state.colors.text_primary,
                state.colors.text_secondary,
                accent,
                if disabled { alpha * 0.4 } else { alpha },
                scale,
                clip,
            );
            if interactive && !disabled {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(bx, y, bw, bar_h),
                    action,
                });
            }
        }

        y += 28.0;

        // 2. Empty state
        if total == 0 {
            let card_h = 40.0;
            fill_rounded_rect(
                &mut pm, inner_x, y, inner_w, card_h, 10.0, elevated, scale, clip,
            );
            let st = TextStyle::medium(&font, 11.5, secondary);
            let msg = "No notifications  ·  You're all caught up";
            let w = self.text.measure_width(msg, &st);
            self.text.draw_text_centered_y(
                &mut pm,
                msg,
                inner_x + (inner_w - w) * 0.5,
                y,
                card_h,
                scale,
                &st,
                clip,
            );
            return;
        }

        // 3. Paged history cards
        let card_h = 40.0;
        let start = page * HISTORY_PAGE_SIZE;
        let entries: Vec<(usize, NotificationHistoryEntry)> = state
            .notification_history
            .iter()
            .enumerate()
            .skip(start)
            .take(HISTORY_PAGE_SIZE)
            .map(|(i, e)| (i, e.clone()))
            .collect();
        for (global_idx, entry) in entries {
            fill_rounded_rect(
                &mut pm, inner_x, y, inner_w, card_h, 10.0, elevated, scale, clip,
            );
            let urg = match entry.urgency {
                NotificationUrgency::Low => state.colors.urgency_low,
                NotificationUrgency::Normal => state.colors.urgency_normal,
                NotificationUrgency::Critical => state.colors.urgency_critical,
            };
            fill_rounded_rect(
                &mut pm,
                inner_x + 6.0,
                y + 9.0,
                2.5,
                card_h - 18.0,
                1.25,
                with_alpha(urg, 0.9 * alpha),
                scale,
                clip,
            );

            let close_sz = 20.0;
            let close_x = inner_x + inner_w - close_sz - 8.0;
            let close_y = y + (card_h - close_sz) * 0.5;
            let time_style = TextStyle::regular(&font, 10.0, secondary);
            let time_w = self.text.measure_width(&entry.timestamp, &time_style);
            let time_x = close_x - 8.0 - time_w;
            let text_x = inner_x + 16.0;
            let text_max = (time_x - text_x - 8.0).max(40.0);

            let summary = if entry.summary.is_empty() {
                entry.app_name.as_str()
            } else {
                entry.summary.as_str()
            };
            let sum_style = TextStyle::semibold(&font, 11.5, primary).with_max_width(text_max);
            self.text
                .draw_text(&mut pm, summary, text_x, y + 5.0, scale, &sum_style, clip);
            self.text.draw_text(
                &mut pm,
                &entry.timestamp,
                time_x,
                y + 6.0,
                scale,
                &time_style,
                clip,
            );

            let body_line = entry.body.replace('\n', " ");
            let detail = match (entry.app_name.is_empty(), body_line.trim().is_empty()) {
                (false, false) => format!("{}  ·  {}", entry.app_name, body_line.trim()),
                (false, true) => entry.app_name.clone(),
                (true, _) => body_line.trim().to_string(),
            };
            let det_style = TextStyle::regular(&font, 10.5, secondary)
                .with_max_width((close_x - text_x - 8.0).max(40.0));
            self.text
                .draw_text(&mut pm, &detail, text_x, y + 21.0, scale, &det_style, clip);

            let action = HitAction::HistoryDismiss(global_idx);
            let hovered = state.hovered_action == Some(action);
            if hovered {
                fill_rounded_rect(
                    &mut pm,
                    close_x,
                    close_y,
                    close_sz,
                    close_sz,
                    close_sz * 0.5,
                    with_alpha(Color::WHITE, 0.12 * alpha),
                    scale,
                    clip,
                );
            }
            draw_icon_close(
                &mut pm,
                close_x + close_sz * 0.5,
                close_y + close_sz * 0.5,
                7.0,
                if hovered { primary } else { secondary },
                scale,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(close_x - 2.0, close_y - 2.0, close_sz + 4.0, close_sz + 4.0),
                    action,
                });
            }
            y += card_h + 6.0;
        }
    }

    /// Render Hub Tab 3: Built-in Appearance & Direct Wallpaper Settings Panel.
    #[allow(clippy::too_many_arguments)]
    fn render_hub_settings_tab(
        &mut self,
        state: &mut NotchState,
        inner_x: f32,
        inner_w: f32,
        mut y: f32,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);
        let track_bg = Color::from_rgba(1.0, 1.0, 1.0, 0.12).unwrap();

        let sec_hdr = TextStyle::medium(&font, 10.5, secondary);

        // 1. Minimalist Theme Presets Row
        self.text
            .draw_text(&mut pm, "Theme", inner_x, y, scale, &sec_hdr, clip);
        y += 15.0;
        let preset_h = 22.0;
        let p_gap = 5.0;
        let p_w = (inner_w - p_gap * (THEME_PRESETS.len() - 1) as f32) / THEME_PRESETS.len() as f32;
        for (i, preset) in THEME_PRESETS.iter().enumerate() {
            let px = inner_x + i as f32 * (p_w + p_gap);
            let is_active = state
                .config
                .appearance
                .background
                .eq_ignore_ascii_case(preset.background);
            let hov = state.hovered_action == Some(HitAction::ApplyThemePreset(i));
            let bg = if is_active {
                with_alpha(accent, 0.22 * alpha)
            } else if hov {
                with_alpha(Color::WHITE, 0.14 * alpha)
            } else {
                elevated
            };
            fill_rounded_rect(&mut pm, px, y, p_w, preset_h, 6.5, bg, scale, clip);
            let l_style =
                TextStyle::medium(&font, 10.5, if is_active { primary } else { secondary });
            let lw = self.text.measure_width(preset.name, &l_style);
            self.text.draw_text_centered_y(
                &mut pm,
                preset.name,
                px + (p_w - lw) * 0.5,
                y,
                preset_h,
                scale,
                &l_style,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(px, y, p_w, preset_h),
                    action: HitAction::ApplyThemePreset(i),
                });
            }
        }
        y += preset_h + 8.0;

        // 2. Accent Color Swatches + Live Muted Tint Slider
        let sw_row_h = 22.0;
        self.text.draw_text_centered_y(
            &mut pm, "Accent", inner_x, y, sw_row_h, scale, &sec_hdr, clip,
        );
        let sw_start = inner_x + 62.0;
        let sw_span = (inner_w - 62.0 - 18.0).max(120.0);
        let sw_step = sw_span / (ACCENT_SWATCHES.len().saturating_sub(1).max(1) as f32);
        for (i, &(_, hex)) in ACCENT_SWATCHES.iter().enumerate() {
            let cx = sw_start + 9.0 + i as f32 * sw_step;
            let cy = y + sw_row_h * 0.5;
            let col = parse_hex_color(hex).unwrap_or(Color::WHITE);
            let selected = state.config.appearance.accent.eq_ignore_ascii_case(hex);
            let hov = state.hovered_action == Some(HitAction::SelectAccentSwatch(i));
            if selected || hov {
                fill_circle(
                    &mut pm,
                    cx,
                    cy,
                    9.2,
                    with_alpha(
                        Color::WHITE,
                        if selected { 0.85 * alpha } else { 0.35 * alpha },
                    ),
                    scale,
                    clip,
                );
            }
            fill_circle(&mut pm, cx, cy, 7.2, with_alpha(col, alpha), scale, clip);
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(cx - 10.0, y, 20.0, sw_row_h),
                    action: HitAction::SelectAccentSwatch(i),
                });
            }
        }
        y += sw_row_h + 5.0;

        // Custom Accent Tint (Hue) slider
        let sl_h = 22.0;
        let sl_x = inner_x + 62.0;
        let sl_w = inner_w - 62.0 - 44.0;
        self.text
            .draw_text_centered_y(&mut pm, "Tint", inner_x, y, sl_h, scale, &sec_hdr, clip);
        let hue_hl = matches!(
            state.hovered_action,
            Some(HitAction::AccentHueSlider { .. })
        ) || matches!(state.drag_target, Some(DragTarget::AccentHue { .. }));
        draw_hue_bar(
            &mut pm,
            sl_x,
            y + sl_h * 0.5,
            sl_w,
            5.5,
            state.accent_hue,
            hue_hl,
            alpha,
            scale,
            clip,
        );
        // Active accent hex chip
        fill_rounded_rect(
            &mut pm,
            inner_x + inner_w - 34.0,
            y + 5.0,
            34.0,
            12.0,
            6.0,
            with_alpha(accent, alpha),
            scale,
            clip,
        );
        if interactive {
            state.hit_regions.push(HitRegion {
                rect: RectF::new(sl_x - 4.0, y, sl_w + 8.0, sl_h),
                action: HitAction::AccentHueSlider { x: sl_x, w: sl_w },
            });
        }
        y += sl_h + 4.0;

        // Surface Opacity slider
        self.text
            .draw_text_centered_y(&mut pm, "Opacity", inner_x, y, sl_h, scale, &sec_hdr, clip);
        let op_hl = matches!(
            state.hovered_action,
            Some(HitAction::BgOpacitySlider { .. })
        ) || matches!(state.drag_target, Some(DragTarget::BgOpacity { .. }));
        let op_norm = ((state.bg_opacity - 0.45) / 0.55).clamp(0.0, 1.0);
        draw_slider(
            &mut pm,
            sl_x,
            y + sl_h * 0.5,
            sl_w,
            5.5,
            op_norm,
            accent,
            track_bg,
            op_hl,
            alpha,
            scale,
            clip,
        );
        let op_txt = format!("{}%", (state.bg_opacity * 100.0).round() as u8);
        let op_style = TextStyle::medium(&font, 10.5, primary);
        let ow = self.text.measure_width(&op_txt, &op_style);
        self.text.draw_text_centered_y(
            &mut pm,
            &op_txt,
            inner_x + inner_w - ow,
            y,
            sl_h,
            scale,
            &op_style,
            clip,
        );
        if interactive {
            state.hit_regions.push(HitRegion {
                rect: RectF::new(sl_x - 4.0, y, sl_w + 8.0, sl_h),
                action: HitAction::BgOpacitySlider { x: sl_x, w: sl_w },
            });
        }
        y += sl_h + 6.0;

        // 3. Animation Feel row
        let anim_h = 22.0;
        self.text
            .draw_text_centered_y(&mut pm, "Motion", inner_x, y, anim_h, scale, &sec_hdr, clip);
        let anims = [
            (AnimationPreset::Snappy, "Snappy"),
            (AnimationPreset::Smooth, "Smooth"),
            (AnimationPreset::Bouncy, "Bouncy"),
        ];
        let a_gap = 6.0;
        let a_w = (inner_w - 62.0 - a_gap * 2.0) / 3.0;
        for (i, (preset, label)) in anims.iter().enumerate() {
            let ax = inner_x + 62.0 + i as f32 * (a_w + a_gap);
            let active = state.config.animation.preset == *preset;
            let hov = state.hovered_action == Some(HitAction::SetAnimPreset(*preset));
            let bg = if active {
                with_alpha(accent, 0.22 * alpha)
            } else if hov {
                with_alpha(Color::WHITE, 0.14 * alpha)
            } else {
                elevated
            };
            fill_rounded_rect(&mut pm, ax, y, a_w, anim_h, 6.5, bg, scale, clip);
            let s = TextStyle::medium(&font, 10.5, if active { primary } else { secondary });
            let lw = self.text.measure_width(label, &s);
            self.text.draw_text_centered_y(
                &mut pm,
                label,
                ax + (a_w - lw) * 0.5,
                y,
                anim_h,
                scale,
                &s,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(ax, y, a_w, anim_h),
                    action: HitAction::SetAnimPreset(*preset),
                });
            }
        }
        y += anim_h + 6.0;

        // 3b. Monitor Selector + Companion Eyes toggle row
        let mon_h = 22.0;
        self.text
            .draw_text_centered_y(&mut pm, "Monitor", inner_x, y, mon_h, scale, &sec_hdr, clip);
        let eyes_w = 56.0;
        let eyes_x = inner_x + inner_w - eyes_w;
        let eyes_on = state.config.companion.enabled;
        let eyes_hov = state.hovered_action == Some(HitAction::ToggleCompanion);
        let eyes_bg = if eyes_on {
            with_alpha(accent, 0.20 * alpha)
        } else if eyes_hov {
            with_alpha(Color::WHITE, 0.14 * alpha)
        } else {
            elevated
        };
        fill_rounded_rect(&mut pm, eyes_x, y, eyes_w, mon_h, 6.5, eyes_bg, scale, clip);
        let eyes_lbl = if eyes_on { "Eyes: On" } else { "Eyes: Off" };
        let eyes_st = TextStyle::regular(&font, 10.0, if eyes_on { primary } else { secondary });
        let elw = self.text.measure_width(eyes_lbl, &eyes_st);
        self.text.draw_text_centered_y(
            &mut pm,
            eyes_lbl,
            eyes_x + (eyes_w - elw) * 0.5,
            y,
            mon_h,
            scale,
            &eyes_st,
            clip,
        );
        if interactive {
            state.hit_regions.push(HitRegion {
                rect: RectF::new(eyes_x, y, eyes_w, mon_h),
                action: HitAction::ToggleCompanion,
            });
        }

        let mon_area_x = inner_x + 62.0;
        let mon_area_w = (eyes_x - mon_area_x - 6.0).max(60.0);
        let shown_outputs = state.available_outputs.len().min(3);
        let pill_count = 1 + shown_outputs;
        let m_gap = 5.0;
        let m_w = (mon_area_w - m_gap * (pill_count - 1) as f32) / pill_count as f32;
        let cur_out = state.config.geometry.output.trim();

        for i in 0..pill_count {
            let mx = mon_area_x + i as f32 * (m_w + m_gap);
            let (label, action, active) = if i == 0 {
                ("Auto", HitAction::SelectOutput(None), cur_out.is_empty())
            } else {
                let idx = i - 1;
                let name = state.available_outputs[idx].name.as_str();
                (name, HitAction::SelectOutput(Some(idx)), cur_out == name)
            };
            let hov = state.hovered_action == Some(action);
            let bg = if active {
                with_alpha(accent, 0.22 * alpha)
            } else if hov {
                with_alpha(Color::WHITE, 0.14 * alpha)
            } else {
                elevated
            };
            fill_rounded_rect(&mut pm, mx, y, m_w, mon_h, 6.5, bg, scale, clip);
            let st = TextStyle::regular(&font, 10.0, if active { primary } else { secondary })
                .with_max_width((m_w - 6.0).max(16.0));
            let lw = self.text.measure_width(label, &st).min(m_w - 6.0);
            self.text.draw_text_centered_y(
                &mut pm,
                label,
                mx + (m_w - lw) * 0.5,
                y,
                mon_h,
                scale,
                &st,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(mx, y, m_w, mon_h),
                    action,
                });
            }
        }
        y += mon_h + 7.0;

        // 4. Direct Wallpaper Picker Card
        let wp_card_h = 90.0;
        fill_rounded_rect(
            &mut pm, inner_x, y, inner_w, wp_card_h, 10.0, elevated, scale, clip,
        );

        draw_icon_wallpaper(
            &mut pm,
            inner_x + 15.0,
            y + 14.0,
            12.5,
            primary,
            scale,
            clip,
        );
        let wp_title = if state.wallpaper_status.is_empty() {
            "Wallpaper".to_string()
        } else {
            format!("Wallpaper  ·  {}", state.wallpaper_status)
        };
        let wt_style = TextStyle::semibold(&font, 11.0, primary).with_max_width(inner_w - 135.0);
        self.text.draw_text(
            &mut pm,
            &wp_title,
            inner_x + 28.0,
            y + 7.5,
            scale,
            &wt_style,
            clip,
        );

        // Prev / Next / Browse buttons on top-right of wallpaper card
        let browse_w = 54.0;
        let nav_w = 22.0;
        let browse_x = inner_x + inner_w - browse_w - 8.0;
        let next_x = browse_x - nav_w - 4.0;
        let prev_x = next_x - nav_w - 4.0;
        let ctrl_y = y + 5.0;
        let ctrl_h = 18.0;

        for (bx, bw, lbl, act) in [
            (prev_x, nav_w, "<", HitAction::WallpaperPrev),
            (next_x, nav_w, ">", HitAction::WallpaperNext),
            (browse_x, browse_w, "Browse", HitAction::WallpaperBrowse),
        ] {
            let hov = state.hovered_action == Some(act);
            fill_rounded_rect(
                &mut pm,
                bx,
                ctrl_y,
                bw,
                ctrl_h,
                5.5,
                if hov {
                    with_alpha(accent, 0.24 * alpha)
                } else {
                    with_alpha(Color::WHITE, 0.08 * alpha)
                },
                scale,
                clip,
            );
            let bs = TextStyle::medium(&font, 10.0, primary);
            let lw = self.text.measure_width(lbl, &bs);
            self.text.draw_text_centered_y(
                &mut pm,
                lbl,
                bx + (bw - lw) * 0.5,
                ctrl_y,
                ctrl_h,
                scale,
                &bs,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(bx, ctrl_y, bw, ctrl_h),
                    action: act,
                });
            }
        }

        // Selectable list of wallpapers (3 per page)
        let list_y = y + 27.0;
        if state.wallpapers.is_empty() {
            let empty_msg = format!(
                "No images in {} — click Browse",
                shorten_home(&state.wallpaper_dir)
            );
            let es = TextStyle::regular(&font, 10.5, secondary).with_max_width(inner_w - 20.0);
            self.text.draw_text(
                &mut pm,
                &empty_msg,
                inner_x + 10.0,
                list_y + 18.0,
                scale,
                &es,
                clip,
            );
        } else {
            let page_start =
                (state.wallpaper_page * 3).min(state.wallpapers.len().saturating_sub(1));
            let slice_end = (page_start + 3).min(state.wallpapers.len());
            let mut ry = list_y;
            let item_h = 18.5;
            for (offset, path) in state.wallpapers[page_start..slice_end].iter().enumerate() {
                let global_idx = page_start + offset;
                let path_str = path.to_string_lossy();
                let is_cur = state.config.wallpaper.current == path_str;
                let hov = state.hovered_action == Some(HitAction::WallpaperSelect(global_idx));
                let bg = if is_cur {
                    with_alpha(accent, 0.18 * alpha)
                } else if hov {
                    with_alpha(Color::WHITE, 0.10 * alpha)
                } else {
                    Color::TRANSPARENT
                };
                if bg.alpha() > 0.002 {
                    fill_rounded_rect(
                        &mut pm,
                        inner_x + 6.0,
                        ry,
                        inner_w - 12.0,
                        item_h,
                        5.5,
                        bg,
                        scale,
                        clip,
                    );
                }
                let fname = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path_str.to_string());
                let fs = TextStyle::regular(&font, 10.5, if is_cur { primary } else { secondary })
                    .with_max_width(inner_w - 42.0);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &fname,
                    inner_x + 12.0,
                    ry,
                    item_h,
                    scale,
                    &fs,
                    clip,
                );
                if is_cur {
                    fill_circle(
                        &mut pm,
                        inner_x + inner_w - 16.0,
                        ry + item_h * 0.5,
                        3.0,
                        with_alpha(accent, alpha),
                        scale,
                        clip,
                    );
                }
                if interactive {
                    state.hit_regions.push(HitRegion {
                        rect: RectF::new(inner_x + 6.0, ry, inner_w - 12.0, item_h),
                        action: HitAction::WallpaperSelect(global_idx),
                    });
                }
                ry += item_h + 2.0;
            }
        }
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

fn shorten_home(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if let Some(rest) = path.strip_prefix(&home) {
            return format!("~{rest}");
        }
    }
    path.to_string()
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

/// Draw a restrained monochrome pill button with a centered label.
#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    text: &mut TextRenderer,
    pm: &mut PixmapMut<'_>,
    font: &str,
    rect: RectF,
    label: &str,
    font_size: f32,
    hovered: bool,
    active: bool,
    text_primary: Color,
    text_secondary: Color,
    accent: Color,
    alpha: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    let bg = if active {
        with_alpha(accent, 0.18 * alpha)
    } else if hovered {
        with_alpha(Color::WHITE, 0.14 * alpha)
    } else {
        with_alpha(Color::WHITE, 0.06 * alpha)
    };
    let radius = rect.h * 0.5;
    fill_rounded_rect(pm, rect.x, rect.y, rect.w, rect.h, radius, bg, scale, clip);
    if active {
        stroke_rounded_rect(
            pm,
            rect.x + 0.5,
            rect.y + 0.5,
            rect.w - 1.0,
            rect.h - 1.0,
            radius - 0.5,
            0.8,
            with_alpha(accent, 0.3 * alpha),
            scale,
            clip,
        );
    }
    let col = if active || hovered {
        with_alpha(text_primary, alpha)
    } else {
        with_alpha(text_secondary, alpha)
    };
    if label == "‹" || label == "›" {
        draw_icon_chevron(
            pm,
            rect.x + rect.w * 0.5,
            rect.y + rect.h * 0.5,
            font_size * 0.62,
            label == "‹",
            col,
            scale,
            clip,
        );
        return;
    }
    let style = TextStyle::regular(font, font_size, col);
    let w = text.measure_width(label, &style);
    text.draw_text_centered_y(
        pm,
        label,
        rect.x + (rect.w - w) * 0.5,
        rect.y,
        rect.h,
        scale,
        &style,
        clip,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::event::{
        ExternalDisplayState, MediaState, NetworkState, NotificationItem, TelemetrySnapshot,
        WifiNetwork, WorkspaceInfo,
    };
    use crate::state::{InternalBacklightState, KbdBacklightState};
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
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::SelectOutput(None)));
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::SelectOutput(Some(1))));
        assert!(state
            .hit_regions
            .iter()
            .any(|h| h.action == HitAction::ToggleCompanion));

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
