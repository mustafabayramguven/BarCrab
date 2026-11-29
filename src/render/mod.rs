//! Pure-CPU frame composer using `tiny-skia` + `cosmic-text` with damage tracking,
//! unified minimalist monochrome styling, and direct RGBA -> `wl_shm` ARGB8888 blitting.

pub mod notch;
pub mod text;
pub mod widgets;

use tiny_skia::{Color, Mask, Pixmap};

use crate::config::{parse_hex_color, with_alpha, AnimationPreset, ACCENT_SWATCHES, THEME_PRESETS};
use crate::event::NotificationUrgency;
use crate::render::notch::{paint_notch_shell, IntRect, NotchGeometry};
use crate::render::text::{TextRenderer, TextStyle};
use crate::render::widgets::{
    draw_discrete_blocks, draw_equalizer, draw_hue_bar, draw_icon_battery, draw_icon_bluetooth,
    draw_icon_ethernet, draw_icon_kbd_light, draw_icon_lock, draw_icon_media_next,
    draw_icon_media_play_pause, draw_icon_media_prev, draw_icon_mic, draw_icon_monitor,
    draw_icon_moon, draw_icon_speaker, draw_icon_sun, draw_icon_wallpaper, draw_icon_wifi,
    draw_slider, fill_circle, fill_rounded_rect, stroke_rounded_rect,
};
use crate::state::{
    DragTarget, HitAction, HitRegion, HubTab, NotchMode, NotchState, OsdKind, RectF,
};
use crate::telemetry::format_net_speed;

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
    /// Returns `(damage_rect, blit_rect)` in physical buffer pixels.
    pub fn render(&mut self, state: &mut NotchState, scale: i32) -> (IntRect, IntRect) {
        let scale = scale.max(1);
        let buf_w = state.canvas_width * scale as u32;
        let buf_h = state.canvas_height * scale as u32;
        let resized = self.ensure_size(buf_w, buf_h);

        let bw = self.pixmap.width() as i32;
        let bh = self.pixmap.height() as i32;
        let scale_f = scale as f32;

        // Clear the whole canvas every frame. It is only a few hundred KB, and a partial clear
        // lets any pixel painted outside the tracked bounds (e.g. hub content while the shell
        // collapses) survive as a ghost trail.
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

        // Enforce the damage invariant: nothing may remain outside `current_rect`, otherwise the
        // compositor never receives damage for it and keeps stale pixels on screen.
        clear_outside_rect(&mut self.pixmap, current_rect);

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

    /// Render the Idle / Compact top-center pill (restrained, balanced, zero clutter).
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
            );
            right_x = clock_x - 10.0;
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

        // Active media equalizer (uses cohesive unified accent!)
        if state.config.modules.media && state.media.active && right_x > cursor_x + 18.0 {
            right_x -= 14.0;
            draw_equalizer(
                &mut pm,
                right_x,
                cy,
                state.equalizer_phase,
                state.media.playing,
                with_alpha(state.colors.accent, 0.92 * alpha),
                scale,
                clip,
            );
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
    ) {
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
            );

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
        }

        y += header_h + 7.0;

        // --- 2. Segmented Tab Bar: Controls | Network | Settings ---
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
                (HubTab::Settings, "Settings"),
            ];
            let seg_w = (inner_w - 4.0) / 3.0;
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
                );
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

        // 1. MPRIS Media Card (when active, cohesive monochrome accent)
        if state.config.modules.media && state.media.active {
            let card_h = 50.0;
            fill_rounded_rect(
                &mut pm, inner_x, y, inner_w, card_h, 11.0, elevated, scale, clip,
            );

            let badge_x = inner_x + 11.0;
            fill_rounded_rect(
                &mut pm,
                badge_x - 2.0,
                y + 9.0,
                22.0,
                22.0,
                6.5,
                with_alpha(accent, 0.14 * alpha),
                scale,
                clip,
            );
            draw_equalizer(
                &mut pm,
                badge_x + 3.0,
                y + 20.0,
                state.equalizer_phase,
                state.media.playing,
                with_alpha(accent, alpha),
                scale,
                clip,
            );

            let controls_w = 86.0;
            let text_x = inner_x + 41.0;
            let text_max_w = (inner_w - 41.0 - controls_w - 10.0).max(40.0);

            let title = if state.media.title.is_empty() {
                state.media.player_name.as_str()
            } else {
                state.media.title.as_str()
            };
            let title_style = TextStyle::semibold(&font, 12.0, primary).with_max_width(text_max_w);
            self.text
                .draw_text(&mut pm, title, text_x, y + 6.0, scale, &title_style);

            let subtitle = if state.media.artist.is_empty() {
                state.media.player_name.as_str()
            } else {
                state.media.artist.as_str()
            };
            let sub_style = TextStyle::regular(&font, 10.5, secondary).with_max_width(text_max_w);
            self.text
                .draw_text(&mut pm, subtitle, text_x, y + 21.0, scale, &sub_style);

            let btn_y = y + 8.0;
            let btn_size = 24.0;
            let btns_start = inner_x + inner_w - controls_w - 4.0;
            let buttons = [
                (btns_start, HitAction::MediaPrev),
                (btns_start + 28.0, HitAction::MediaPlayPause),
                (btns_start + 56.0, HitAction::MediaNext),
            ];
            for (bx, action) in buttons {
                let is_hov = state.hovered_action == Some(action);
                let bg = if action == HitAction::MediaPlayPause {
                    with_alpha(accent, if is_hov { 0.28 * alpha } else { 0.18 * alpha })
                } else if is_hov {
                    with_alpha(Color::WHITE, 0.12 * alpha)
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

            let prog_x = inner_x + 11.0;
            let prog_w = inner_w - 22.0;
            let prog_y = y + card_h - 8.0;
            fill_rounded_rect(
                &mut pm,
                prog_x,
                prog_y,
                prog_w,
                2.8,
                1.4,
                with_alpha(Color::WHITE, 0.11 * alpha),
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
                    2.8,
                    1.4,
                    with_alpha(accent, alpha),
                    scale,
                    clip,
                );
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
            self.text
                .draw_text(&mut pm, "CPU", inner_x + 9.0, y + 6.0, scale, &k_style);
            let cpu_txt = format!("{:.0}%", state.telemetry.cpu_percent);
            let cw = self.text.measure_width(&cpu_txt, &v_style);
            self.text.draw_text(
                &mut pm,
                &cpu_txt,
                inner_x + col_w - cw - 9.0,
                y + 5.5,
                scale,
                &v_style,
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
                .draw_text(&mut pm, "RAM", ram_x + 9.0, y + 6.0, scale, &k_style);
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
            self.text
                .draw_text(&mut pm, net_name, net_x + 23.0, y + 5.5, scale, &n_lbl);

            let speed_txt = format!(
                "↓{}  ↑{}",
                format_net_speed(state.telemetry.net_rx_bps),
                format_net_speed(state.telemetry.net_tx_bps)
            );
            let sp_style = TextStyle::regular(&font, 9.8, secondary).with_max_width(col_w - 16.0);
            self.text
                .draw_text(&mut pm, &speed_txt, net_x + 9.0, y + 20.0, scale, &sp_style);
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(net_x, y, col_w, card_h),
                    action: HitAction::SelectTab(HubTab::Network),
                });
            }

            y += card_h + 6.0;
        }

        // 4. Clean Quick Info Footer (Full Date · Active Window | Battery)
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
            self.text
                .draw_text_centered_y(&mut pm, &bat_txt, bx, footer_y, 18.0, scale, &bat_style);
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

        let left_footer = if state.active_window.is_empty() {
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
        self.text
            .draw_text(&mut pm, &title, inner_x + 38.0, y + 8.0, scale, &t_style);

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
        self.text
            .draw_text(&mut pm, &sub, inner_x + 38.0, y + 26.0, scale, &sub_style);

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
        );
        self.text.draw_text(
            &mut pm,
            &tx_str,
            inner_x + inner_w - tx_w - 12.0,
            y + 26.0,
            scale,
            &spd_s,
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
                .draw_text_centered_y(&mut pm, label, text_x, y, btn_h, scale, &l_style);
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
            .draw_text(&mut pm, "Theme", inner_x, y, scale, &sec_hdr);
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
        self.text
            .draw_text_centered_y(&mut pm, "Accent", inner_x, y, sw_row_h, scale, &sec_hdr);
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
            .draw_text_centered_y(&mut pm, "Tint", inner_x, y, sl_h, scale, &sec_hdr);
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
            .draw_text_centered_y(&mut pm, "Opacity", inner_x, y, sl_h, scale, &sec_hdr);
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
            .draw_text_centered_y(&mut pm, "Motion", inner_x, y, anim_h, scale, &sec_hdr);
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
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(ax, y, a_w, anim_h),
                    action: HitAction::SetAnimPreset(*preset),
                });
            }
        }
        y += anim_h + 8.0;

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

        fill_rounded_rect(
            &mut pm,
            inner_x,
            14.0 + slide_y,
            3.0,
            (geom.height - 32.0).max(20.0),
            1.5,
            with_alpha(urg_color, alpha),
            scale,
            clip,
        );

        let badge_cx = inner_x + 24.0;
        let badge_cy = 34.0 + slide_y;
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
    }

    /// Render the Transient OSD pill (unified cohesive accent across Audio/Brightness/Kbd).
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
            slide_y,
            geom.height,
            scale,
            &val_style,
        );

        let bar_x = inner_x + 28.0;
        let bar_w = (inner_w - 28.0 - vw - 12.0).max(40.0);

        if let Some(sub_label) = label_text {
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

/// Zero out every pixel of `pixmap` that lies outside `rect`.
fn clear_outside_rect(pixmap: &mut Pixmap, rect: IntRect) {
    let bw = pixmap.width() as i32;
    let bh = pixmap.height() as i32;
    let r = rect.clamp(bw, bh);
    let stride = (bw as usize) * 4;
    let data = pixmap.data_mut();
    if r.is_empty() {
        data.fill(0);
        return;
    }
    data[..(r.y as usize) * stride].fill(0);
    data[((r.y + r.height) as usize) * stride..].fill(0);
    for y in r.y..(r.y + r.height) {
        let row = (y as usize) * stride;
        data[row..row + (r.x as usize) * 4].fill(0);
        data[row + ((r.x + r.width) as usize) * 4..row + stride].fill(0);
    }
}

/// Zero out only the pixels inside `rect` in `pixmap`.
#[allow(dead_code)]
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

        // 2. Expanded Hub — Controls, Network, and Settings tabs
        state.set_mode(NotchMode::ExpandedHub);
        for tab in [HubTab::Controls, HubTab::Network, HubTab::Settings] {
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
}
