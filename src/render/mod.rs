//! Pure-CPU frame composer using `tiny-skia` + `cosmic-text` with damage tracking
//! and direct RGBA -> `wl_shm` ARGB8888 blitting.

pub mod notch;
pub mod text;
pub mod widgets;

use tiny_skia::{Color, Mask, Pixmap};

use crate::config::with_alpha;
use crate::event::NotificationUrgency;
use crate::render::notch::{paint_notch_shell, IntRect, NotchGeometry};
use crate::render::text::{TextRenderer, TextStyle};
use crate::render::widgets::{
    draw_discrete_blocks, draw_equalizer, draw_icon_battery, draw_icon_kbd_light,
    draw_icon_media_next, draw_icon_media_play_pause, draw_icon_media_prev, draw_icon_monitor,
    draw_icon_moon, draw_icon_speaker, draw_icon_sun, draw_slider, fill_circle, fill_rounded_rect,
};
use crate::state::{HitAction, HitRegion, NotchMode, NotchState, OsdKind, RectF};

/// Owns the persistent `tiny-skia` offscreen canvas, text shaper, and damage rect history.
pub struct Renderer {
    pixmap: Pixmap,
    text: TextRenderer,
    last_painted_rect: Option<IntRect>,
    /// Tracks the last two frame rects so double-buffered `wl_shm` swaps never leave stale pixels.
    prev_painted_rect: Option<IntRect>,
}

impl Renderer {
    pub fn new(width: u32, height: u32) -> Self {
        let pixmap = Pixmap::new(width.max(1), height.max(1)).expect("allocate render pixmap");
        Self {
            pixmap,
            text: TextRenderer::new(),
            last_painted_rect: None,
            prev_painted_rect: None,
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
        self.prev_painted_rect = None;
        true
    }

    /// Render the current `NotchState` frame into the offscreen pixmap.
    ///
    /// Returns `(damage_rect, blit_rect)` in physical buffer pixels:
    /// - `damage_rect`: region to submit to `wl_surface.damage_buffer`
    /// - `blit_rect`: union including the previous double-buffer frame so recycled SHM slots stay spotless.
    pub fn render(&mut self, state: &mut NotchState, scale: i32) -> (IntRect, IntRect) {
        let scale = scale.max(1);
        let buf_w = state.canvas_width * scale as u32;
        let buf_h = state.canvas_height * scale as u32;
        let resized = self.ensure_size(buf_w, buf_h);

        let bw = self.pixmap.width() as i32;
        let bh = self.pixmap.height() as i32;
        let scale_f = scale as f32;

        // Clear ONLY the region painted on the previous frame (fast partial zeroing).
        if let Some(prev) = self.last_painted_rect {
            clear_pixmap_rect(&mut self.pixmap, prev);
        }

        let geom = state.current_geometry();
        let current_rect = geom.logical_paint_bounds().scale(scale).clamp(bw, bh);

        // Determine subtle contextual accent glow for the notch shell
        let accent_glow = resolve_shell_glow(state);

        // 1. Paint obsidian notch shell + concave wings + 1px inner rim + interior clip mask
        let clip_mask = {
            let mut pm = self.pixmap.as_mut();
            paint_notch_shell(&mut pm, &geom, &state.colors, scale_f, accent_glow)
        };

        // 2. Rebuild hit-test regions for the active primary state
        state.hit_regions.clear();

        let compact_alpha = state.springs.compact_opacity.unit_clamped();
        let hub_alpha = state.springs.hub_opacity.unit_clamped();
        let notif_alpha = state.springs.notif_opacity.unit_clamped();
        let osd_alpha = state.springs.osd_opacity.unit_clamped();

        // Render cross-fading state views cleanly inside the notch bounds
        if compact_alpha > 0.015 {
            self.render_compact(
                state,
                &geom,
                compact_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::Idle),
            );
        }
        if hub_alpha > 0.015 {
            self.render_expanded_hub(
                state,
                &geom,
                hub_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::ExpandedHub),
            );
        }
        if notif_alpha > 0.015 {
            self.render_notification(
                state,
                &geom,
                notif_alpha,
                scale_f,
                clip_mask.as_ref(),
                matches!(state.mode, NotchMode::Notification),
            );
        }
        if osd_alpha > 0.015 {
            self.render_osd(state, &geom, osd_alpha, scale_f, clip_mask.as_ref());
        }

        let damage_rect = if resized {
            IntRect::new(0, 0, bw, bh)
        } else {
            self.last_painted_rect
                .map_or(current_rect, |prev| prev.union(current_rect))
                .clamp(bw, bh)
        };

        let blit_rect = if resized {
            IntRect::new(0, 0, bw, bh)
        } else {
            self.prev_painted_rect
                .map_or(damage_rect, |older| older.union(damage_rect))
                .clamp(bw, bh)
        };

        self.prev_painted_rect = self.last_painted_rect;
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

    /// Render the Idle / Compact top-center pill.
    fn render_compact(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let slide_y = (1.0 - alpha) * -4.0;
        let pad_x = 14.0;
        let left = geom.left() + pad_x;
        let right = geom.right() - pad_x;
        let cy = geom.height * 0.5 + slide_y;

        // 1. Left side: Workspace indicators (crisp active capsule + subtle inactive dots)
        let mut cursor_x = left;
        if state.config.modules.workspaces {
            if state.workspaces.is_empty() {
                // Subtle placeholder pulse dot on generic compositors without workspace IPC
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
                    let pill_w = if ws.active { 18.0 } else { 7.0 };
                    let pill_h = 7.0;
                    let col = if ws.active {
                        with_alpha(state.colors.accent, alpha)
                    } else if ws.urgent {
                        with_alpha(state.colors.urgency_critical, alpha)
                    } else if ws.occupied {
                        with_alpha(state.colors.text_secondary, 0.72 * alpha)
                    } else {
                        with_alpha(state.colors.text_secondary, 0.30 * alpha)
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

        // 2. Right side: Clock + contextual status pills (only when relevant!)
        let mut right_x = right;

        // Clock on the far right (clean tabular balance)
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
            );
            right_x = clock_x - 10.0;
        }

        // DND pill (only when enabled)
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

        // Low battery warning pill (only when low & discharging)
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
            );
            right_x -= 6.0;
        }

        // Muted audio icon (only when muted)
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
        }

        // Active media indicator: mini animated equalizer (playing) or subtle accent dot (paused)
        if state.config.modules.media && state.media.active && right_x > cursor_x + 18.0 {
            right_x -= 14.0;
            draw_equalizer(
                &mut pm,
                right_x,
                cy,
                state.equalizer_phase,
                state.media.playing,
                with_alpha(state.colors.accent_secondary, alpha),
                scale,
                clip,
            );
        }
    }

    /// Render the Expanded Control Hub (header + MPRIS + audio/brightness/kbd sliders + quick footer).
    fn render_expanded_hub(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let mut pm = self.pixmap.as_mut();
        let slide_y = (1.0 - alpha) * -10.0;
        let pad_x = 18.0;
        let inner_x = geom.left() + pad_x;
        let inner_w = (geom.width - pad_x * 2.0).max(80.0);
        let mut y = 12.0 + slide_y;

        let font = state.config.appearance.font_family.clone();
        let base_size = state.config.appearance.font_size;
        let primary = with_alpha(state.colors.text_primary, alpha);
        let secondary = with_alpha(state.colors.text_secondary, alpha);
        let accent = state.colors.accent;
        let elevated = with_alpha(state.colors.surface_elevated, alpha);

        // --- 1. Header Row: Workspaces (left) | DND Toggle + Clock (right) ---
        let header_h = 24.0;
        let header_cy = y + header_h * 0.5;
        let mut wx = inner_x;

        if state.config.modules.workspaces && !state.workspaces.is_empty() {
            for ws in state.workspaces.iter().take(9) {
                let is_hov = state.hovered_action == Some(HitAction::Workspace(ws.id));
                let pill_w = if ws.active { 26.0 } else { 20.0 };
                let bg = if ws.active {
                    with_alpha(accent, alpha)
                } else if is_hov {
                    with_alpha(Color::WHITE, 0.16 * alpha)
                } else if ws.occupied {
                    elevated
                } else {
                    with_alpha(Color::WHITE, 0.05 * alpha)
                };
                fill_rounded_rect(&mut pm, wx, y + 2.0, pill_w, 20.0, 10.0, bg, scale, clip);

                let text_col = if ws.active {
                    with_alpha(Color::from_rgba8(10, 12, 18, 255), alpha)
                } else {
                    with_alpha(
                        state.colors.text_primary,
                        if ws.occupied {
                            0.9 * alpha
                        } else {
                            0.5 * alpha
                        },
                    )
                };
                let label_style = TextStyle::semibold(&font, 11.0, text_col);
                let lw = self.text.measure_width(&ws.label, &label_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &ws.label,
                    wx + (pill_w - lw) * 0.5,
                    y + 2.0,
                    20.0,
                    scale,
                    &label_style,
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
            );
        }

        // Right header: Clock + DND pill button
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
        );

        let dnd_w = 24.0;
        let dnd_x = clock_x - dnd_w - 8.0;
        let dnd_hov = state.hovered_action == Some(HitAction::ToggleDnd);
        let dnd_bg = if state.dnd {
            with_alpha(accent, 0.25 * alpha)
        } else if dnd_hov {
            with_alpha(Color::WHITE, 0.14 * alpha)
        } else {
            elevated
        };
        fill_rounded_rect(
            &mut pm,
            dnd_x,
            y + 2.0,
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
            11.0,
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

        y += header_h + 8.0;

        // --- 2. MPRIS Media Card (when active) ---
        if state.config.modules.media && state.media.active {
            let card_h = 54.0;
            fill_rounded_rect(
                &mut pm, inner_x, y, inner_w, card_h, 12.0, elevated, scale, clip,
            );

            // Equalizer accent badge on left of card
            let badge_x = inner_x + 12.0;
            let badge_cy = y + 22.0;
            fill_rounded_rect(
                &mut pm,
                badge_x - 2.0,
                y + 10.0,
                24.0,
                24.0,
                7.0,
                with_alpha(state.colors.accent_secondary, 0.16 * alpha),
                scale,
                clip,
            );
            draw_equalizer(
                &mut pm,
                badge_x + 4.0,
                badge_cy,
                state.equalizer_phase,
                state.media.playing,
                with_alpha(state.colors.accent_secondary, alpha),
                scale,
                clip,
            );

            // Track title & artist
            let controls_w = 88.0;
            let text_x = inner_x + 44.0;
            let text_max_w = (inner_w - 44.0 - controls_w - 10.0).max(40.0);

            let title = if state.media.title.is_empty() {
                state.media.player_name.as_str()
            } else {
                state.media.title.as_str()
            };
            let title_style = TextStyle::semibold(&font, 12.5, primary).with_max_width(text_max_w);
            self.text
                .draw_text(&mut pm, title, text_x, y + 7.0, scale, &title_style);

            let subtitle = if state.media.artist.is_empty() {
                state.media.player_name.as_str()
            } else {
                state.media.artist.as_str()
            };
            let sub_style = TextStyle::regular(&font, 11.0, secondary).with_max_width(text_max_w);
            self.text
                .draw_text(&mut pm, subtitle, text_x, y + 23.0, scale, &sub_style);

            // Transport controls: Prev / Play-Pause / Next
            let btn_y = y + 9.0;
            let btn_size = 24.0;
            let btns_start = inner_x + inner_w - controls_w - 4.0;

            let buttons = [
                (btns_start, HitAction::MediaPrev),
                (btns_start + 29.0, HitAction::MediaPlayPause),
                (btns_start + 58.0, HitAction::MediaNext),
            ];
            for (bx, action) in buttons {
                let is_hov = state.hovered_action == Some(action);
                let bg = if action == HitAction::MediaPlayPause {
                    with_alpha(accent, if is_hov { 0.35 * alpha } else { 0.22 * alpha })
                } else if is_hov {
                    with_alpha(Color::WHITE, 0.14 * alpha)
                } else {
                    Color::TRANSPARENT
                };
                if bg.alpha() > 0.004 {
                    fill_rounded_rect(
                        &mut pm, bx, btn_y, btn_size, btn_size, 12.0, bg, scale, clip,
                    );
                }
                let cx = bx + btn_size * 0.5;
                let cy = btn_y + btn_size * 0.5;
                match action {
                    HitAction::MediaPrev => {
                        draw_icon_media_prev(&mut pm, cx, cy, 11.0, primary, scale, clip);
                    }
                    HitAction::MediaPlayPause => {
                        draw_icon_media_play_pause(
                            &mut pm,
                            cx,
                            cy,
                            11.5,
                            state.media.playing,
                            primary,
                            scale,
                            clip,
                        );
                    }
                    HitAction::MediaNext => {
                        draw_icon_media_next(&mut pm, cx, cy, 11.0, primary, scale, clip);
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

            // Sleek bottom media progress bar
            let prog_x = inner_x + 12.0;
            let prog_w = inner_w - 24.0;
            let prog_y = y + card_h - 9.0;
            fill_rounded_rect(
                &mut pm,
                prog_x,
                prog_y,
                prog_w,
                3.0,
                1.5,
                with_alpha(Color::WHITE, 0.12 * alpha),
                scale,
                clip,
            );
            let frac = state.springs.media_progress.unit_clamped();
            if frac > 0.005 {
                fill_rounded_rect(
                    &mut pm,
                    prog_x,
                    prog_y,
                    (prog_w * frac).max(3.0),
                    3.0,
                    1.5,
                    with_alpha(state.colors.accent_secondary, alpha),
                    scale,
                    clip,
                );
            }

            y += card_h + 8.0;
        }

        // --- 3. Interactive Sliders & Lighting Stack ---
        let row_h = 28.0;
        let label_w = 82.0;
        let readout_w = 40.0;
        let icon_w = 24.0;
        let slider_x = inner_x + icon_w + label_w;
        let slider_w = (inner_w - icon_w - label_w - readout_w - 8.0).max(60.0);
        let track_bg = Color::from_rgba(1.0, 1.0, 1.0, 0.12).unwrap();

        // 3a. Audio Volume
        if state.config.modules.audio && state.audio_available {
            let cy = y + row_h * 0.5;
            let mute_hov = state.hovered_action == Some(HitAction::AudioMute);
            if mute_hov {
                fill_rounded_rect(
                    &mut pm,
                    inner_x - 2.0,
                    y + 3.0,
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
                13.0,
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
            );

            let highlighted = matches!(state.hovered_action, Some(HitAction::AudioSlider { .. }))
                || matches!(
                    state.drag_target,
                    Some(crate::state::DragTarget::Audio { .. })
                );
            let slider_col = if state.audio_muted {
                state.colors.text_secondary
            } else {
                accent
            };
            draw_slider(
                &mut pm,
                slider_x,
                cy,
                slider_w,
                6.0,
                if state.audio_muted {
                    0.0
                } else {
                    state.springs.volume.unit_clamped()
                },
                slider_col,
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
            let val_style = TextStyle::medium(&font, 11.5, primary);
            let vw = self.text.measure_width(&val_text, &val_style);
            self.text.draw_text_centered_y(
                &mut pm,
                &val_text,
                inner_x + inner_w - vw,
                y,
                row_h,
                scale,
                &val_style,
            );

            y += row_h + 2.0;
        }

        // 3b. Internal Laptop Display Brightness (auto-hidden if absent)
        if state.config.brightness.enable_internal {
            if let Some(internal) = state.internal_backlight.clone() {
                let cy = y + row_h * 0.5;
                draw_icon_sun(&mut pm, inner_x + 9.0, cy, 13.0, primary, scale, clip);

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
                );

                let highlighted = matches!(
                    state.hovered_action,
                    Some(HitAction::InternalBrightnessSlider { .. })
                ) || matches!(
                    state.drag_target,
                    Some(crate::state::DragTarget::InternalBrightness { .. })
                );
                draw_slider(
                    &mut pm,
                    slider_x,
                    cy,
                    slider_w,
                    6.0,
                    state.springs.internal_brightness.unit_clamped(),
                    Color::from_rgba8(245, 194, 116, 255),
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
                let val_style = TextStyle::medium(&font, 11.5, primary);
                let vw = self.text.measure_width(&val_text, &val_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &val_text,
                    inner_x + inner_w - vw,
                    y,
                    row_h,
                    scale,
                    &val_style,
                );

                y += row_h + 2.0;
            }
        }

        // 3c. External Monitor Brightness sliders via ddcutil (auto-hidden if none detected)
        if state.config.brightness.enable_ddcutil {
            let displays = state.external_displays.clone();
            for disp in displays.iter().take(4) {
                let cy = y + row_h * 0.5;
                draw_icon_monitor(&mut pm, inner_x + 9.0, cy, 13.0, primary, scale, clip);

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
                );

                let highlighted = matches!(
                    state.hovered_action,
                    Some(HitAction::ExternalBrightnessSlider { bus, .. }) if bus == disp.bus
                ) || matches!(
                    state.drag_target,
                    Some(crate::state::DragTarget::ExternalBrightness { bus, .. }) if bus == disp.bus
                );
                let val = state.springs.external_value(disp.bus, disp.brightness);
                draw_slider(
                    &mut pm,
                    slider_x,
                    cy,
                    slider_w,
                    6.0,
                    val,
                    Color::from_rgba8(125, 207, 255, 255),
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
                let val_style = TextStyle::medium(&font, 11.5, primary);
                let vw = self.text.measure_width(&val_text, &val_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &val_text,
                    inner_x + inner_w - vw,
                    y,
                    row_h,
                    scale,
                    &val_style,
                );

                y += row_h + 2.0;
            }
        }

        // 3d. Keyboard Backlight segmented level control or slider (auto-hidden if unsupported)
        if state.config.brightness.enable_kbd_backlight {
            if let Some(kbd) = state.kbd_backlight {
                let cy = y + row_h * 0.5;
                draw_icon_kbd_light(&mut pm, inner_x + 9.0, cy, 13.0, primary, scale, clip);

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
                );

                let kbd_accent = Color::from_rgba8(187, 154, 247, 255);
                if kbd.is_discrete() {
                    // Off button + discrete illuminated blocks 1..=max
                    let off_w = 28.0;
                    let off_hov =
                        state.hovered_action == Some(HitAction::KbdBacklightLevel { level: 0 });
                    let off_bg = if kbd.level == 0 {
                        with_alpha(kbd_accent, 0.28 * alpha)
                    } else if off_hov {
                        with_alpha(Color::WHITE, 0.16 * alpha)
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
                        10.0,
                        kbd.level,
                        kbd.max,
                        kbd_accent,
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
                    let highlighted = matches!(
                        state.hovered_action,
                        Some(HitAction::KbdBacklightSlider { .. })
                    ) || matches!(
                        state.drag_target,
                        Some(crate::state::DragTarget::KbdBacklight { .. })
                    );
                    draw_slider(
                        &mut pm,
                        slider_x,
                        cy,
                        slider_w,
                        6.0,
                        state.springs.kbd_backlight.unit_clamped(),
                        kbd_accent,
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
                let val_style = TextStyle::medium(&font, 11.5, primary);
                let vw = self.text.measure_width(&val_text, &val_style);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &val_text,
                    inner_x + inner_w - vw,
                    y,
                    row_h,
                    scale,
                    &val_style,
                );

                y += row_h + 2.0;
            }
        }

        // --- 4. Quick Info Footer: Full Date + Active Window | CPU / RAM Telemetry ---
        let footer_y = (geom.height - 28.0 + slide_y).max(y + 4.0);
        // Subtle 1px divider hairline
        fill_rounded_rect(
            &mut pm,
            inner_x,
            footer_y - 5.0,
            inner_w,
            1.0,
            0.5,
            with_alpha(Color::WHITE, 0.08 * alpha),
            scale,
            clip,
        );

        let telem_str = if state.config.modules.telemetry && state.telemetry.ram_total_gib > 0.0 {
            format!(
                "CPU {:2.0}%  RAM {:.1}G",
                state.telemetry.cpu_percent, state.telemetry.ram_used_gib
            )
        } else {
            String::new()
        };

        let telem_style = TextStyle::regular(&font, 11.0, secondary);
        let telem_w = if telem_str.is_empty() {
            0.0
        } else {
            self.text.measure_width(&telem_str, &telem_style)
        };
        if !telem_str.is_empty() {
            self.text.draw_text_centered_y(
                &mut pm,
                &telem_str,
                inner_x + inner_w - telem_w,
                footer_y,
                20.0,
                scale,
                &telem_style,
            );
        }

        let left_footer = if state.active_window.is_empty() {
            state.date_text.clone()
        } else {
            format!("{}  ·  {}", state.date_text, state.active_window)
        };
        let left_budget = (inner_w - telem_w - 12.0).max(40.0);
        let footer_style = TextStyle::regular(&font, 11.0, secondary).with_max_width(left_budget);
        self.text.draw_text_centered_y(
            &mut pm,
            &left_footer,
            inner_x,
            footer_y,
            20.0,
            scale,
            &footer_style,
        );
    }

    /// Render the interactive D-Bus Notification morph card.
    fn render_notification(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) {
        let Some(notif) = state.active_notification.clone() else {
            return;
        };

        let mut pm = self.pixmap.as_mut();
        let slide_y = (1.0 - alpha) * -8.0;
        let pad_x = 16.0;
        let inner_x = geom.left() + pad_x;
        let inner_w = (geom.width - pad_x * 2.0).max(80.0);
        let font = state.config.appearance.font_family.clone();

        let urg_color = match notif.urgency {
            NotificationUrgency::Low => state.colors.urgency_low,
            NotificationUrgency::Normal => state.colors.urgency_normal,
            NotificationUrgency::Critical => state.colors.urgency_critical,
        };

        // Urgency vertical accent bar
        fill_rounded_rect(
            &mut pm,
            inner_x,
            14.0 + slide_y,
            3.5,
            (geom.height - 32.0).max(20.0),
            2.0,
            with_alpha(urg_color, alpha),
            scale,
            clip,
        );

        // App circular initial badge
        let badge_cx = inner_x + 24.0;
        let badge_cy = 34.0 + slide_y;
        fill_circle(
            &mut pm,
            badge_cx,
            badge_cy,
            14.0,
            with_alpha(urg_color, 0.22 * alpha),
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
        );

        // Text content column
        let text_x = inner_x + 46.0;
        let text_w = (inner_w - 50.0).max(60.0);

        // App name + queue count badge
        let mut header_label = if notif.app_name.is_empty() {
            "Notification".to_string()
        } else {
            notif.app_name.clone()
        };
        if !state.notification_queue.is_empty() {
            header_label.push_str(&format!("  (+{})", state.notification_queue.len()));
        }
        let app_style = TextStyle::medium(
            &font,
            10.5,
            with_alpha(state.colors.text_secondary, 0.9 * alpha),
        )
        .with_max_width(text_w);
        self.text.draw_text(
            &mut pm,
            &header_label,
            text_x,
            12.0 + slide_y,
            scale,
            &app_style,
        );

        // Summary title
        let title_style =
            TextStyle::semibold(&font, 13.0, with_alpha(state.colors.text_primary, alpha))
                .with_max_width(text_w);
        self.text.draw_text(
            &mut pm,
            &notif.summary,
            text_x,
            28.0 + slide_y,
            scale,
            &title_style,
        );

        // Body (wrapped cleanly up to configured `max_body_lines`)
        if !notif.body.is_empty() {
            let body_style =
                TextStyle::regular(&font, 11.5, with_alpha(state.colors.text_secondary, alpha))
                    .with_max_width(text_w)
                    .with_max_lines(state.config.notifications.max_body_lines.clamp(1, 3));
            self.text.draw_text(
                &mut pm,
                &notif.body,
                text_x,
                46.0 + slide_y,
                scale,
                &body_style,
            );
        }

        // Subtle auto-dismiss hairline along the bottom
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
                with_alpha(urg_color, 0.72 * alpha),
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
    }

    /// Render the Transient OSD pill (Audio, Internal Brightness, External DDC Brightness, Keyboard Backlight).
    fn render_osd(
        &mut self,
        state: &NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
    ) {
        let Some(osd) = state.last_osd.as_ref() else {
            return;
        };

        let mut pm = self.pixmap.as_mut();
        let slide_y = (1.0 - alpha) * -5.0;
        let pad_x = 18.0;
        let inner_x = geom.left() + pad_x;
        let inner_w = (geom.width - pad_x * 2.0).max(80.0);
        let cy = geom.height * 0.5 + slide_y;
        let font = state.config.appearance.font_family.clone();
        let primary = with_alpha(state.colors.text_primary, alpha);
        let track_bg = Color::from_rgba(1.0, 1.0, 1.0, 0.14).unwrap();

        let (accent_col, label_text, value_text) = match osd {
            OsdKind::Audio { volume, muted } => {
                let col = if *muted {
                    state.colors.urgency_critical
                } else {
                    state.colors.accent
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
                let col = Color::from_rgba8(245, 194, 116, 255);
                draw_icon_sun(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    with_alpha(col, alpha),
                    scale,
                    clip,
                );
                (col, None, format!("{percent}%"))
            }
            OsdKind::ExternalBrightness { name, percent, .. } => {
                let col = Color::from_rgba8(125, 207, 255, 255);
                draw_icon_monitor(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    with_alpha(col, alpha),
                    scale,
                    clip,
                );
                (col, Some(name.as_str()), format!("{percent}%"))
            }
            OsdKind::KeyboardBacklight { level, max } => {
                let col = Color::from_rgba8(187, 154, 247, 255);
                draw_icon_kbd_light(
                    &mut pm,
                    inner_x + 9.0,
                    cy,
                    15.0,
                    with_alpha(col, alpha),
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
                (col, None, txt)
            }
        };

        let val_style = TextStyle::semibold(&font, 12.5, primary);
        let vw = self.text.measure_width(&value_text, &val_style);
        self.text.draw_text_centered_y(
            &mut pm,
            &value_text,
            inner_x + inner_w - vw,
            slide_y,
            geom.height,
            scale,
            &val_style,
        );

        let bar_x = inner_x + 28.0;
        let bar_w = (inner_w - 28.0 - vw - 12.0).max(40.0);

        if let Some(sub_label) = label_text {
            // Two-tier compact layout for external monitors: sleek name above, spring bar below
            let lbl_style =
                TextStyle::medium(&font, 10.5, with_alpha(state.colors.text_secondary, alpha))
                    .with_max_width(bar_w);
            self.text
                .draw_text(&mut pm, sub_label, bar_x, 7.0 + slide_y, scale, &lbl_style);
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
                    7.0,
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
                7.0,
                state.springs.osd_value.unit_clamped(),
                accent_col,
                track_bg,
                false,
                alpha,
                scale,
                clip,
            );
        }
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
            return Some((c, notif_a));
        }
    }
    let osd_a = state.springs.osd_opacity.unit_clamped();
    if osd_a > 0.05 {
        if let Some(osd) = &state.last_osd {
            let c = match osd {
                OsdKind::Audio { muted: true, .. } => state.colors.urgency_critical,
                OsdKind::Audio { .. } => state.colors.accent,
                OsdKind::InternalBrightness { .. } => Color::from_rgba8(245, 194, 116, 255),
                OsdKind::ExternalBrightness { .. } => Color::from_rgba8(125, 207, 255, 255),
                OsdKind::KeyboardBacklight { .. } => Color::from_rgba8(187, 154, 247, 255),
            };
            return Some((c, osd_a * 0.8));
        }
    }
    let hub_a = state.springs.hub_opacity.unit_clamped();
    if hub_a > 0.05 {
        return Some((state.colors.accent, hub_a * 0.45));
    }
    None
}

/// Zero out only the pixels inside `rect` in `pixmap`.
fn clear_pixmap_rect(pixmap: &mut Pixmap, rect: IntRect) {
    let bw = pixmap.width() as i32;
    let bh = pixmap.height() as i32;
    let r = rect.clamp(bw, bh);
    if r.is_empty() {
        return;
    }
    let stride = (bw as usize) * 4;
    let data = pixmap.data_mut();
    for y in r.y..(r.y + r.height) {
        let start = (y as usize) * stride + (r.x as usize) * 4;
        let len = (r.width as usize) * 4;
        data[start..start + len].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::event::{
        ExternalDisplayState, MediaState, NotificationItem, TelemetrySnapshot, WorkspaceInfo,
    };
    use crate::state::{InternalBacklightState, KbdBacklightState};

    #[test]
    fn renders_all_states_and_settles_to_zero_idle_redraw() {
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
        };
        state.telemetry = TelemetrySnapshot {
            cpu_percent: 12.0,
            ram_used_gib: 6.4,
            ram_total_gib: 32.0,
        };

        let mut renderer = Renderer::new(state.canvas_width, state.canvas_height);
        let mut shm_buf = vec![0u8; (state.canvas_width * state.canvas_height * 4) as usize];

        // 1. Idle state
        let (dmg, blit) = renderer.render(&mut state, 1);
        assert!(!dmg.is_empty());
        renderer.blit_to_argb8888(&mut shm_buf, blit);
        // Top-left corner outside notch must stay completely transparent
        assert_eq!(&shm_buf[0..4], &[0, 0, 0, 0]);
        // Top-center inside notch must be painted (alpha > 0)
        let center_idx = ((state.canvas_width / 2) as usize + 8 * state.canvas_width as usize) * 4;
        assert!(shm_buf[center_idx + 3] > 180);

        // 2. Expanded Hub -> advance until settled -> verify zero idle redraw!
        state.set_mode(NotchMode::ExpandedHub);
        for _ in 0..240 {
            if !state.tick_animations(1.0 / 60.0) {
                break;
            }
        }
        assert!(
            !state.needs_animation_frame(),
            "settled hub with paused media must stop requesting frames"
        );
        let (hub_dmg, _) = renderer.render(&mut state, 1);
        assert!(hub_dmg.height > 120);
        assert!(!state.hit_regions.is_empty());

        // 3. Notification state
        state.set_mode(NotchMode::Idle);
        assert!(state.push_notification(NotificationItem {
            id: 1,
            app_name: "Cargo".into(),
            summary: "Release Ready".into(),
            body: "BarCrab compiled cleanly with LTO.".into(),
            urgency: NotificationUrgency::Normal,
            timeout_ms: Some(4000),
            has_default_action: true,
        }));
        for _ in 0..60 {
            state.tick_animations(1.0 / 60.0);
        }
        let (notif_dmg, _) = renderer.render(&mut state, 1);
        assert!(!notif_dmg.is_empty());

        // 4. Transient OSD state (discrete keyboard backlight blocks)
        state.trigger_osd(OsdKind::KeyboardBacklight { level: 2, max: 3 });
        for _ in 0..60 {
            state.tick_animations(1.0 / 60.0);
        }
        let (osd_dmg, _) = renderer.render(&mut state, 1);
        assert!(!osd_dmg.is_empty());
    }
}
