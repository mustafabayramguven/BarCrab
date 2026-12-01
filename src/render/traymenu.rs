//! Tray (DBusMenu) menu drawn inside the notch.
//!
//! - Header: app icon + name, or ‹ submenu title; the crab eyes stand in the middle
//! - Rows: check / radio gutter, label, shortcut or › for submenus, separators,
//!   dimmed disabled items, a light pill under the highlighted row
//! - Two pincers grip the highlighted row and glide with the shared claw spring

use tiny_skia::{Color, Mask};

use crate::config::with_alpha;
use crate::dbus::menu::ToggleKind;
use crate::render::crab::draw_pincer;
use crate::render::launcher::stroke_pts;
use crate::render::notch::NotchGeometry;
use crate::render::text::TextStyle;
use crate::render::widgets::{draw_tray_icon_rgba, fill_circle, fill_rounded_rect};
use crate::render::{EyeAnchor, Renderer};
use crate::state::{HitAction, HitRegion, NotchState, RectF};
use crate::traymenu::{HEADER_H, MAX_ROWS, ROW_H, SEP_H};

impl Renderer {
    /// Render the open tray menu. Returns the standing-eyes anchor in the header.
    pub(super) fn render_tray_menu(
        &mut self,
        state: &mut NotchState,
        geom: &NotchGeometry,
        alpha: f32,
        scale: f32,
        clip: Option<&Mask>,
        interactive: bool,
    ) -> Option<EyeAnchor> {
        let menu = state.tray_menu.clone()?;
        let a = alpha.clamp(0.0, 1.0);
        let left = geom.left();
        let width = geom.width;
        let cx = geom.center_x;
        let font = state.config.appearance.font_family.clone();
        let primary = state.colors.text_primary;
        let secondary = state.colors.text_secondary;
        let ink = state.colors.background_bottom;

        let anchor = state.config.companion.enabled.then_some(EyeAnchor {
            cx,
            socket_y: HEADER_H - 5.0,
            eye_scale: 1.18,
            curious_floor: 0.25,
            flip: 1.0,
        });

        let mut pm = self.pixmap.as_mut();

        // --- Header: ‹ submenu title, or app icon + name ---
        let head_x = left + 18.0;
        let head_max = (cx - 30.0 - head_x).max(20.0);
        if let Some(sub) = menu.submenu_title() {
            let hov = state.hovered_action == Some(HitAction::TrayMenuBack);
            let col = with_alpha(if hov { primary } else { secondary }, a);
            stroke_pts(
                &mut pm,
                &[
                    (head_x + 5.0, HEADER_H * 0.5 - 6.0),
                    (head_x, HEADER_H * 0.5),
                    (head_x + 5.0, HEADER_H * 0.5 + 6.0),
                ],
                false,
                col,
                1.8,
                scale,
                clip,
            );
            let st = TextStyle::semibold(&font, 12.0, col).with_max_width(head_max - 14.0);
            self.text.draw_text_centered_y(
                &mut pm,
                sub,
                head_x + 14.0,
                0.0,
                HEADER_H,
                scale,
                &st,
                clip,
            );
            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(left + 6.0, 6.0, head_max + 18.0, HEADER_H - 12.0),
                    action: HitAction::TrayMenuBack,
                });
            }
        } else {
            let mut tx = head_x;
            if let Some(ref icon) = menu.icon {
                draw_tray_icon_rgba(
                    &mut pm,
                    icon,
                    head_x,
                    HEADER_H * 0.5 - 9.0,
                    18.0,
                    a,
                    scale,
                    clip,
                );
                tx += 26.0;
            }
            let st = TextStyle::regular(&font, 11.5, with_alpha(secondary, a))
                .with_max_width((head_max - (tx - head_x)).max(10.0));
            self.text.draw_text_centered_y(
                &mut pm,
                &menu.title,
                tx,
                0.0,
                HEADER_H,
                scale,
                &st,
                clip,
            );
        }

        // --- Rows ---
        let row_x = left + 14.0;
        let row_w = (width - 28.0).max(40.0);
        let rows = menu.rows();
        let gutter = rows.iter().any(|n| n.toggle != ToggleKind::None);
        let label_x = row_x + if gutter { 32.0 } else { 12.0 };
        let mut y = HEADER_H;
        let mut grip_y: Option<f32> = None;
        for (idx, node) in menu.visible_window() {
            if node.separator {
                fill_rounded_rect(
                    &mut pm,
                    row_x + 10.0,
                    y + SEP_H * 0.5 - 0.5,
                    row_w - 20.0,
                    1.0,
                    0.5,
                    with_alpha(Color::WHITE, 0.08 * a),
                    scale,
                    clip,
                );
                y += SEP_H;
                continue;
            }
            let active = node.is_activatable();
            let lit = active && menu.selected == Some(idx);
            if lit {
                fill_rounded_rect(
                    &mut pm,
                    row_x,
                    y + 2.0,
                    row_w,
                    ROW_H - 4.0,
                    10.0,
                    with_alpha(Color::from_rgba8(240, 240, 243, 255), 0.96 * a),
                    scale,
                    clip,
                );
                grip_y = Some(y + ROW_H * 0.5);
            }
            let fg = if lit {
                with_alpha(ink, a)
            } else if active {
                with_alpha(primary, a)
            } else {
                with_alpha(secondary, 0.55 * a)
            };
            let mid = y + ROW_H * 0.5;

            // Toggle gutter
            match node.toggle {
                ToggleKind::Check if node.toggled => {
                    stroke_pts(
                        &mut pm,
                        &[
                            (row_x + 11.0, mid + 0.5),
                            (row_x + 14.5, mid + 4.0),
                            (row_x + 21.0, mid - 4.0),
                        ],
                        false,
                        fg,
                        1.9,
                        scale,
                        clip,
                    );
                }
                ToggleKind::Radio => {
                    let ring = 5.5;
                    fill_circle(&mut pm, row_x + 16.0, mid, ring, fg, scale, clip);
                    fill_circle(
                        &mut pm,
                        row_x + 16.0,
                        mid,
                        ring - 1.8,
                        if lit {
                            Color::from_rgba8(240, 240, 243, 255)
                        } else {
                            state.colors.background_bottom
                        },
                        scale,
                        clip,
                    );
                    if node.toggled {
                        fill_circle(&mut pm, row_x + 16.0, mid, 2.2, fg, scale, clip);
                    }
                }
                _ => {}
            }

            // Right side: › for submenus, else the shortcut
            let mut right_room = 12.0;
            if node.submenu {
                let chev_x = row_x + row_w - 16.0;
                stroke_pts(
                    &mut pm,
                    &[
                        (chev_x - 2.5, mid - 5.0),
                        (chev_x + 2.5, mid),
                        (chev_x - 2.5, mid + 5.0),
                    ],
                    false,
                    fg,
                    1.8,
                    scale,
                    clip,
                );
                right_room = 30.0;
            } else if !node.shortcut.is_empty() {
                let st = TextStyle::regular(
                    &font,
                    10.5,
                    if lit {
                        with_alpha(ink, 0.7 * a)
                    } else {
                        with_alpha(secondary, a)
                    },
                );
                let sw = self.text.measure_width(&node.shortcut, &st).min(120.0);
                self.text.draw_text_centered_y(
                    &mut pm,
                    &node.shortcut,
                    row_x + row_w - 12.0 - sw,
                    y,
                    ROW_H,
                    scale,
                    &st,
                    clip,
                );
                right_room = sw + 24.0;
            }

            let max_w = (row_x + row_w - right_room - label_x).max(10.0);
            let st = if lit {
                TextStyle::semibold(&font, 12.5, fg).with_max_width(max_w)
            } else {
                TextStyle::regular(&font, 12.5, fg).with_max_width(max_w)
            };
            self.text.draw_text_centered_y(
                &mut pm,
                &node.label,
                label_x,
                y,
                ROW_H,
                scale,
                &st,
                clip,
            );

            if interactive {
                state.hit_regions.push(HitRegion {
                    rect: RectF::new(row_x, y, row_w, ROW_H),
                    action: HitAction::TrayMenuRow(idx),
                });
            }
            y += ROW_H;
        }

        // Scroll thumb for long menus
        let total = rows.len();
        if total > MAX_ROWS {
            let track_top = HEADER_H + 4.0;
            let track_h = (y - track_top - 4.0).max(10.0);
            let thumb_h = (track_h * MAX_ROWS as f32 / total as f32).max(14.0);
            let max_scroll = (total - MAX_ROWS) as f32;
            let thumb_y = track_top + (track_h - thumb_h) * (menu.scroll as f32 / max_scroll);
            fill_rounded_rect(
                &mut pm,
                row_x + row_w + 4.0,
                thumb_y,
                3.0,
                thumb_h,
                1.5,
                with_alpha(Color::WHITE, 0.18 * a),
                scale,
                clip,
            );
        }

        // --- Pincers gripping the highlighted row ---
        if let Some(gy) = grip_y {
            if state.springs.claw_y.current < 1.0 {
                state.springs.claw_y.snap(gy);
            }
            state.springs.claw_y.set_target(gy);
            let py = state.springs.claw_y.current;
            let vel = state.springs.claw_y.velocity.abs();
            let open =
                (0.3 + (vel / 700.0).min(0.55) + 0.5 * state.springs.claw_snap.unit_clamped())
                    .min(1.0);
            let outline = with_alpha(Color::from_rgba8(236, 237, 242, 255), 0.95 * a);
            let fill = with_alpha(state.colors.background_bottom, a);
            for (side, wall_x) in [(-1.0_f32, row_x), (1.0_f32, row_x + row_w)] {
                // Palms sit just outside the pill so the jaws close on its edge.
                let arm_from = wall_x + side * 13.0;
                let palm = (wall_x + side * 3.5, py);
                stroke_pts(
                    &mut pm,
                    &[(arm_from, py + 3.0), palm],
                    false,
                    outline,
                    5.0,
                    scale,
                    None,
                );
                stroke_pts(
                    &mut pm,
                    &[(arm_from, py + 3.0), palm],
                    false,
                    fill,
                    2.8,
                    scale,
                    None,
                );
                draw_pincer(
                    &mut pm,
                    palm,
                    (-side, 0.0),
                    1.28,
                    open,
                    fill,
                    outline,
                    scale,
                    None,
                );
            }
        }

        anchor
    }
}
