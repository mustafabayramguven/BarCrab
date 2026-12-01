//! Built-in wallpaper engine, app side: one `Layer::Background` surface per monitor.
//!
//! - Decoding runs on a worker thread, one monitor at a time, so at most one extra
//!   screen-sized frame exists while a transition plays (the 100 MB budget).
//! - Each surface owns a single shm buffer. Transitions write the changed pixels into it
//!   in place (see `wallengine::transition`) and damage only that area; when the
//!   animation ends the decoded frame is dropped and the engine sleeps (0 % CPU).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use calloop::timer::{TimeoutAction, Timer};
use calloop::RegistrationToken;
use smithay_client_toolkit::compositor::Region;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerSurface,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use tracing::{info, warn};
use wayland_client::protocol::{wl_output, wl_shm};

use super::BarCrabApp;
use crate::event::AppEvent;
use crate::wallengine::decode::{render_file_isolated, Frame};
use crate::wallengine::{parse_fill, transition, Placement, TransitionKind};

/// Animation tick while a transition plays (~60 fps).
const TICK: Duration = Duration::from_millis(16);

pub(super) struct WallSurface {
    output: wl_output::WlOutput,
    name: String,
    pub(super) layer: LayerSurface,
    /// Logical size from `configure`.
    logical: (u32, u32),
    scale: i32,
    configured: bool,
    /// One shm buffer at rest; a second one only while a transition plays (the
    /// compositor may hold the shown buffer until it is replaced).
    slots: Vec<WallSlot>,
    front: Option<usize>,
    /// (physical size, generation) of the picture fully on screen.
    shown: Option<Key>,
    /// (physical size, generation) of the decode in flight / transition running.
    requested: Option<Key>,
    pending: Option<Pending>,
}

type Key = (u32, u32, u64);

/// A buffer in its own pool, so dropping it really returns the memory.
struct WallSlot {
    pool: SlotPool,
    buffer: Buffer,
    w: i32,
    h: i32,
    /// Progress of the running transition this buffer already shows; `None` = unknown.
    progress: Option<f32>,
}

impl WallSurface {
    fn physical(&self) -> (u32, u32) {
        let s = self.scale.max(1) as u32;
        (self.logical.0 * s, self.logical.1 * s)
    }

    fn key(&self, generation: u64) -> Key {
        let (w, h) = self.physical();
        (w, h, generation)
    }

    /// Needs a new frame: not on screen yet and not already being produced.
    fn needs_decode(&self, generation: u64) -> bool {
        let k = self.key(generation);
        self.configured && self.shown != Some(k) && self.requested != Some(k)
    }
}

struct Pending {
    path: String,
    frame: Frame,
    kind: TransitionKind,
    started: Option<Instant>,
}

#[derive(Default)]
pub(super) struct WallEngine {
    pub(super) surfaces: Vec<WallSurface>,
    tick: Option<RegistrationToken>,
    slideshow: Option<RegistrationToken>,
    decoding: bool,
    generation: u64,
    announced: String,
}

impl BarCrabApp {
    fn wall_active(&self) -> bool {
        let cfg = &self.state.config.wallpaper;
        cfg.builtin() && !cfg.current.trim().is_empty()
    }

    /// Create / drop background surfaces so there is exactly one per monitor.
    pub(super) fn wall_sync_surfaces(&mut self) {
        if !self.wall_active() {
            if !self.wall.surfaces.is_empty() {
                self.wall.surfaces.clear();
                self.wall.decoding = false;
                Self::cancel_timer(&self.loop_handle, &mut self.wall.tick);
            }
            return;
        }
        let outputs: Vec<(wl_output::WlOutput, String, i32, (u32, u32))> = self
            .output_state
            .outputs()
            .filter_map(|o| {
                let info = self.output_state.info(&o)?;
                let name = info.name.clone()?;
                let logical = info
                    .logical_size
                    .map(|(w, h)| (w.max(1) as u32, h.max(1) as u32))
                    .unwrap_or((1920, 1080));
                Some((o, name, info.scale_factor.max(1), logical))
            })
            .collect();
        self.wall.surfaces.retain(|s| {
            outputs
                .iter()
                .any(|(o, n, _, _)| *o == s.output && *n == s.name)
        });
        for (out, name, scale, logical) in outputs {
            if let Some(s) = self.wall.surfaces.iter_mut().find(|s| s.output == out) {
                s.scale = scale;
                continue;
            }
            let surface = self.compositor_state.create_surface(&self.qh);
            let layer = self.layer_shell.create_layer_surface(
                &self.qh,
                surface,
                Layer::Background,
                Some("barcrab-wallpaper"),
                Some(&out),
            );
            layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
            layer.set_exclusive_zone(-1);
            layer.set_size(0, 0);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            if let Ok(region) = Region::new(&self.compositor_state) {
                layer
                    .wl_surface()
                    .set_input_region(Some(region.wl_region()));
            }
            layer.commit();
            self.wall.surfaces.push(WallSurface {
                output: out,
                name,
                layer,
                logical,
                scale,
                configured: false,
                slots: Vec::new(),
                front: None,
                shown: None,
                requested: None,
                pending: None,
            });
        }
        self.wall_pump();
    }

    /// `configure` for one of our background surfaces. Returns `false` if not ours.
    pub(super) fn wall_configure(&mut self, layer: &LayerSurface, size: (u32, u32)) -> bool {
        let Some(s) = self
            .wall
            .surfaces
            .iter_mut()
            .find(|s| s.layer.wl_surface() == layer.wl_surface())
        else {
            return false;
        };
        if size.0 > 0 && size.1 > 0 {
            s.logical = size;
        }
        s.configured = true;
        self.wall_pump();
        true
    }

    pub(super) fn wall_closed(&mut self, layer: &LayerSurface) -> bool {
        let before = self.wall.surfaces.len();
        self.wall
            .surfaces
            .retain(|s| s.layer.wl_surface() != layer.wl_surface());
        before != self.wall.surfaces.len()
    }

    /// Something that changes the picture (path, placement, fill) changed: redraw all.
    pub(super) fn wall_invalidate(&mut self) {
        self.wall.generation = self.wall.generation.wrapping_add(1);
        self.wall_sync_surfaces();
    }

    /// Start decoding for the next monitor that needs a new frame (one at a time).
    fn wall_pump(&mut self) {
        if self.wall.decoding || !self.wall_active() {
            return;
        }
        if self.wall.surfaces.iter().any(|s| s.pending.is_some()) {
            return; // finish the running transition first: bounds peak memory
        }
        let cfg = self.state.config.wallpaper.clone();
        let generation = self.wall.generation;
        let Some(s) = self
            .wall
            .surfaces
            .iter_mut()
            .find(|s| s.needs_decode(generation))
        else {
            return;
        };
        s.requested = Some(s.key(generation));
        let (w, h) = s.physical();
        let name = s.name.clone();
        let path = crate::wallpaper::expand_tilde(&cfg.current)
            .to_string_lossy()
            .to_string();
        let placement = Placement::parse(&cfg.mode);
        let fill = parse_fill(&cfg.fill_color);
        let tx = self.event_tx.clone();
        self.wall.decoding = true;
        let spawned = std::thread::Builder::new()
            .name("barcrab-wall-decode".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let started = Instant::now();
                let frame =
                    render_file_isolated(std::path::Path::new(&path), w, h, placement, fill);
                if frame.is_ok() {
                    info!(
                        "Wallpaper decoded for {name} ({w}x{h}) in {} ms",
                        started.elapsed().as_millis()
                    );
                }
                let _ = tx.send(AppEvent::WallpaperFrame {
                    output: name,
                    path,
                    generation,
                    frame: frame.map(Box::new),
                });
            });
        if spawned.is_err() {
            self.wall.decoding = false;
        }
    }

    pub(super) fn wall_frame_ready(
        &mut self,
        output: String,
        path: String,
        generation: u64,
        frame: Result<Box<Frame>, String>,
    ) {
        self.wall.decoding = false;
        let frame = match frame {
            Ok(f) => f,
            Err(err) => {
                warn!("Wallpaper decode failed: {err}");
                // Keep `requested` so the same broken file is not retried in a loop.
                self.state.wallpaper_status = err;
                self.request_redraw();
                self.wall_pump();
                return;
            }
        };
        let kind = TransitionKind::parse(&self.state.config.wallpaper.transition);
        let stale = generation != self.wall.generation;
        if let Some(s) = self.wall.surfaces.iter_mut().find(|s| s.name == output) {
            if stale || s.physical() != (frame.width, frame.height) {
                s.requested = None; // outdated: `wall_pump` asks again
            } else {
                let first = s.shown.is_none();
                s.pending = Some(Pending {
                    path,
                    frame: *frame,
                    kind: if first { TransitionKind::None } else { kind },
                    started: None,
                });
            }
        }
        self.wall_start_tick();
        self.wall_pump();
    }

    fn wall_start_tick(&mut self) {
        if self.wall.tick.is_some() || !self.wall.surfaces.iter().any(|s| s.pending.is_some()) {
            return;
        }
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(1)),
            |_, _, app: &mut BarCrabApp| {
                if app.wall_tick() {
                    TimeoutAction::ToDuration(TICK)
                } else {
                    app.wall.tick = None;
                    TimeoutAction::Drop
                }
            },
        ) {
            self.wall.tick = Some(tok);
        }
    }

    /// Advance every running transition one step. Returns `true` while any remain.
    fn wall_tick(&mut self) -> bool {
        let now = Instant::now();
        let dur = Duration::from_millis(
            u64::from(self.state.config.wallpaper.transition_ms).clamp(1, 10_000),
        );
        let origin_y = self.state.config.geometry.compact_height as f32;
        let mut finished: Vec<String> = Vec::new();
        for s in &mut self.wall.surfaces {
            let Some(p) = s.pending.as_mut() else {
                continue;
            };
            let (w, h) = (p.frame.width, p.frame.height);
            let (bw, bh) = (w as i32, h as i32);
            let stride = bw * 4;
            if s.slots.iter().any(|sl| (sl.w, sl.h) != (bw, bh)) {
                s.slots.clear(); // monitor size changed: old pictures are useless
                s.front = None;
            }
            if s.front.is_none() {
                p.kind = TransitionKind::None; // nothing on screen to transition from
            }
            let started = *p.started.get_or_insert(now);
            let t = if p.kind == TransitionKind::None {
                1.0
            } else {
                (now.saturating_duration_since(started).as_secs_f32() / dur.as_secs_f32()).min(1.0)
            };
            // A buffer the compositor has released (prefer the one not on screen) …
            let mut pick = (0..s.slots.len())
                .filter(|&i| Some(i) != s.front)
                .chain(s.front)
                .find(|&i| {
                    let sl = &mut s.slots[i];
                    sl.buffer.canvas(&mut sl.pool).is_some()
                });
            // … or a second one while the first is still held.
            if pick.is_none() && s.slots.len() < 2 {
                let slot = SlotPool::new((stride * bh) as usize, &self.shm)
                    .ok()
                    .and_then(|mut pool| {
                        let (buffer, _) = pool
                            .create_buffer(bw, bh, stride, wl_shm::Format::Argb8888)
                            .ok()?;
                        Some(WallSlot {
                            pool,
                            buffer,
                            w: bw,
                            h: bh,
                            progress: None,
                        })
                    });
                if let Some(slot) = slot {
                    s.slots.push(slot);
                    pick = Some(s.slots.len() - 1);
                }
            }
            let Some(i) = pick else {
                continue; // both buffers busy: next tick
            };
            // Fresh buffer: start it from what is on screen (or from scratch).
            if s.slots[i].progress.is_none() {
                match s.front.filter(|&f| f != i) {
                    Some(f) => {
                        let (a, b) = if f < i {
                            let (l, r) = s.slots.split_at_mut(i);
                            (&mut l[f], &mut r[0])
                        } else {
                            let (l, r) = s.slots.split_at_mut(f);
                            (&mut r[0], &mut l[i])
                        };
                        let src_slot = a.buffer.slot();
                        let src = a.pool.raw_data_mut(&src_slot);
                        if let Some(dst) = b.buffer.canvas(&mut b.pool) {
                            let n = dst.len().min(src.len());
                            dst[..n].copy_from_slice(&src[..n]);
                        }
                        b.progress = a.progress;
                    }
                    None => p.kind = TransitionKind::None,
                }
            }
            let sl = &mut s.slots[i];
            let from = sl.progress.unwrap_or(0.0);
            let Some(canvas) = sl.buffer.canvas(&mut sl.pool) else {
                continue;
            };
            let origin = (w as f32 * 0.5, origin_y * s.scale.max(1) as f32);
            let damage = if t > from {
                transition::step(p.kind, canvas, &p.frame.bgra, w, h, origin, from, t)
            } else {
                None
            };
            sl.progress = Some(t.max(from));
            if damage.is_some() || s.front != Some(i) {
                let d = damage.unwrap_or(transition::Damage {
                    x: 0,
                    y: 0,
                    w: bw,
                    h: bh,
                });
                let surf = s.layer.wl_surface();
                surf.set_buffer_scale(s.scale.max(1));
                surf.damage_buffer(d.x, d.y, d.w, d.h);
                if sl.buffer.attach_to(surf).is_ok() {
                    s.layer.commit();
                    s.front = Some(i);
                }
            }
            if t >= 1.0 && s.front == Some(i) {
                s.shown = s.requested;
                finished.push(p.path.clone());
                s.pending = None; // drops the decoded frame
                                  // Keep only the buffer on screen; it is the start of the next transition.
                let keep = s.slots.swap_remove(i);
                s.slots.clear();
                s.slots.push(WallSlot {
                    progress: Some(0.0),
                    ..keep
                });
                s.front = Some(0);
            }
        }
        if let Some(path) = finished.into_iter().next() {
            if self.wall.announced != path {
                self.wall.announced = path;
                self.state.wallpaper_status = "Uygulandı".into();
                if self.state.config.tools.chameleon {
                    self.request_chameleon_palette();
                }
                self.request_redraw();
            }
            self.wall_pump();
        }
        self.wall.surfaces.iter().any(|s| s.pending.is_some())
    }

    /// Show `path`: built-in engine, or hand it to swww / hyprpaper / swaybg.
    pub(super) fn set_wallpaper(&mut self, path: PathBuf) {
        let path_str = path.to_string_lossy().to_string();
        if self.state.config.wallpaper.builtin() {
            self.state.config.wallpaper.current = path_str;
            self.state.wallpaper_status = "Uygulanıyor…".into();
            self.persist_config();
            self.wall_invalidate();
        } else {
            self.state.wallpaper_status = "Applying…".into();
            self.wallpaper.apply(
                path,
                self.state.config.wallpaper.command.clone(),
                self.event_tx.clone(),
            );
        }
        self.request_redraw();
    }

    /// Next / previous (`delta`) or random (`0`) image from the wallpaper folder.
    pub(super) fn wallpaper_step(&mut self, delta: i32) {
        if self.state.wallpapers.is_empty() {
            let (dir, files) =
                crate::wallpaper::discover_wallpapers(&self.state.config.wallpaper.directory);
            self.state.wallpaper_dir = dir.to_string_lossy().to_string();
            self.state.wallpapers = files;
        }
        let n = self.state.wallpapers.len();
        if n == 0 {
            self.state.wallpaper_status = "Klasörde resim yok".into();
            self.request_redraw();
            return;
        }
        let current = crate::wallpaper::expand_tilde(&self.state.config.wallpaper.current);
        let idx = self.state.wallpapers.iter().position(|p| *p == current);
        let next = if delta == 0 {
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(0);
            let mut pick = seed % n;
            if Some(pick) == idx && n > 1 {
                pick = (pick + 1) % n;
            }
            pick
        } else {
            match idx {
                Some(i) => (i as i64 + i64::from(delta)).rem_euclid(n as i64) as usize,
                None => 0,
            }
        };
        if let Some(path) = self.state.wallpapers.get(next).cloned() {
            self.set_wallpaper(path);
        }
    }

    /// (Re)arm the slideshow timer from `[wallpaper] slideshow_minutes`.
    pub(super) fn wall_schedule_slideshow(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.wall.slideshow);
        let minutes = self.state.config.wallpaper.slideshow_minutes;
        if minutes == 0 {
            return;
        }
        let every = Duration::from_secs(u64::from(minutes.min(24 * 60)) * 60);
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(every),
            move |_, _, app: &mut BarCrabApp| {
                app.wallpaper_step(1);
                TimeoutAction::ToDuration(every)
            },
        ) {
            self.wall.slideshow = Some(tok);
        }
    }

    /// Wallpaper fields that change the picture, to detect real changes on reload.
    pub(super) fn wall_signature(&self) -> (bool, String, String, String) {
        let w = &self.state.config.wallpaper;
        (
            w.builtin(),
            w.current.clone(),
            w.mode.to_ascii_lowercase(),
            w.fill_color.to_ascii_lowercase(),
        )
    }
}
