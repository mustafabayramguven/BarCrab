//! Wayland client runtime for `barcrab-lock`:
//! - Production mode: `ext-session-lock-v1` (Hyprland, Niri, Sway, MangoWM, dwl, River, etc.)
//!   with full multi-monitor support, live monitor hotplug, pre-lock `zwlr_screencopy_manager_v1`
//!   capture for `screenshot_blur`, cursor hiding, `xkbcommon` keyboard + repeat + Caps Lock,
//!   and clean `unlock()` + `roundtrip()` teardown.
//! - Preview / Windowed mode (`--preview` / `--windowed`): opens a standard resizable
//!   `xdg_toplevel` window so every animation and password state can be tested safely without
//!   locking the Wayland session.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle};
use chrono::{Local, Timelike};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::{registry_queue_init, GlobalList};
use smithay_client_toolkit::reexports::client::protocol::{
    wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use smithay_client_toolkit::reexports::protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers,
};
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::session_lock::{
    SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
    SessionLockSurfaceConfigure,
};
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use tiny_skia::Pixmap;
use tracing::{debug, info, warn};

use crate::lock::background::{
    load_static_backdrop_source, pixmap_from_shm_capture, prepare_blurred_backdrop,
};
use crate::lock::config::{LockBackgroundMode, LockConfig};
use crate::lock::pam::{AuthOutcome, AuthWorker};
use crate::lock::render::{blit_pixmap_to_argb8888, LockRenderer};
use crate::lock::state::LockState;

/// Per-surface Wayland render state (either a per-monitor `SessionLockSurface` or the preview `Window`).
enum SurfaceRole {
    Lock {
        lock_surface: SessionLockSurface,
        output: wl_output::WlOutput,
        output_name: String,
    },
    PreviewWindow {
        window: Window,
    },
}

struct ManagedSurface {
    role: SurfaceRole,
    width: u32,
    height: u32,
    scale: i32,
    configured: bool,
    frame_pending: bool,
    dirty: bool,
    pool: SlotPool,
    /// Pre-blurred backdrop sized for this surface's physical resolution (when `image` / `screenshot_blur`).
    backdrop: Option<Pixmap>,
    backdrop_dims: (u32, u32),
    /// Raw captured screenshot for this output (when `screenshot_blur` succeeded before locking).
    raw_capture: Option<Pixmap>,
}

impl ManagedSurface {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match &self.role {
            SurfaceRole::Lock { lock_surface, .. } => lock_surface.wl_surface(),
            SurfaceRole::PreviewWindow { window } => window.wl_surface(),
        }
    }

    fn output_id(&self) -> Option<u32> {
        match &self.role {
            SurfaceRole::Lock { output, .. } => Some(output.id().protocol_id()),
            SurfaceRole::PreviewWindow { .. } => None,
        }
    }

    fn output_name(&self) -> &str {
        match &self.role {
            SurfaceRole::Lock { output_name, .. } => output_name.as_str(),
            SurfaceRole::PreviewWindow { .. } => "preview",
        }
    }
}

/// Active Wayland screencopy capture job for a single monitor before session lock engages.
struct ScreencopyJob {
    output_id: u32,
    width: u32,
    height: u32,
    stride: u32,
    format: Option<wl_shm::Format>,
    y_invert: bool,
    pool: Option<SlotPool>,
    buffer: Option<Buffer>,
    /// Raw copy target slice length (`stride * height`).
    byte_len: usize,
    done: bool,
    failed: bool,
    captured: Option<Pixmap>,
}

struct LockApp {
    registry_state: RegistryState,
    compositor_state: CompositorState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    session_lock_state: Option<SessionLockState>,
    session_lock: Option<SessionLock>,
    xdg_shell: Option<XdgShell>,

    qh: QueueHandle<Self>,
    loop_handle: LoopHandle<'static, Self>,

    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    modifiers: Modifiers,

    surfaces: Vec<ManagedSurface>,
    primary_surface_idx: usize,
    static_backdrop_src: Option<Pixmap>,
    captured_outputs: HashMap<u32, Pixmap>,
    screencopy_jobs: Vec<ScreencopyJob>,

    renderer: LockRenderer,
    scratch_pixmap: Option<Pixmap>,
    state: LockState,
    auth_worker: AuthWorker,
    last_tick: Option<Instant>,
    grace_pointer_accum: f32,

    lock_acquired: bool,
    unlocked_cleanly: bool,
    exit: bool,
}

/// Run the Wayland lockscreen (either real `ext-session-lock-v1` or `--preview` `xdg_toplevel`).
pub fn run_wayland_lock(
    config: LockConfig,
    preview_mode: bool,
    preview_password: String,
) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| {
        format!("Could not connect to Wayland display (is WAYLAND_DISPLAY set?): {e}")
    })?;

    let (globals, mut event_queue) = registry_queue_init::<LockApp>(&conn)
        .map_err(|e| format!("Failed to initialize Wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<LockApp> =
        EventLoop::try_new().map_err(|e| format!("Failed to create calloop event loop: {e}"))?;
    let loop_handle = event_loop.handle();

    let compositor_state = CompositorState::bind(&globals, &qh)
        .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm unavailable: {e}"))?;
    let output_state = OutputState::new(&globals, &qh);
    let seat_state = SeatState::new(&globals, &qh);
    let registry_state = RegistryState::new(&globals);

    let (session_lock_state, xdg_shell) = if preview_mode {
        let shell = XdgShell::bind(&globals, &qh)
            .map_err(|e| format!("xdg_wm_base unavailable for --preview mode: {e}"))?;
        (None, Some(shell))
    } else {
        (Some(SessionLockState::new(&globals, &qh)), None)
    };

    let (auth_worker, auth_rx) = AuthWorker::spawn(
        config.general.pam_service.clone(),
        if preview_mode {
            Some(preview_password.clone())
        } else {
            None
        },
    );

    let static_backdrop_src = load_static_backdrop_source(&config.background);
    let state = LockState::new(
        config,
        preview_mode,
        if preview_mode {
            Some(preview_password.as_str())
        } else {
            None
        },
    );

    let mut app = LockApp {
        registry_state,
        compositor_state,
        output_state,
        seat_state,
        shm,
        session_lock_state,
        session_lock: None,
        xdg_shell,
        qh: qh.clone(),
        loop_handle: loop_handle.clone(),
        keyboard: None,
        pointer: None,
        modifiers: Modifiers::default(),
        surfaces: Vec::new(),
        primary_surface_idx: 0,
        static_backdrop_src,
        captured_outputs: HashMap::new(),
        screencopy_jobs: Vec::new(),
        renderer: LockRenderer::new(),
        scratch_pixmap: None,
        state,
        auth_worker,
        last_tick: None,
        grace_pointer_accum: 0.0,
        lock_acquired: false,
        unlocked_cleanly: false,
        exit: false,
    };

    // Initial roundtrip so `wl_output`s, `wl_seat`s, and monitor names are discovered
    event_queue
        .roundtrip(&mut app)
        .map_err(|e| format!("Wayland initial roundtrip failed: {e}"))?;

    // Capture live desktop screenshots BEFORE engaging session lock when `mode = "screenshot_blur"`
    if !preview_mode && app.state.config.background.mode == LockBackgroundMode::ScreenshotBlur {
        app.try_capture_screenshots(&globals, &mut event_queue);
    }

    if preview_mode {
        app.open_preview_window()?;
    } else {
        app.engage_session_lock()?;
    }

    // Wire asynchronous PAM / preview auth outcome channel into calloop
    loop_handle
        .insert_source(auth_rx, |ev, _, app: &mut LockApp| {
            if let calloop::channel::Event::Msg(AuthOutcome { success }) = ev {
                app.state.on_auth_result(success);
                app.mark_all_dirty_and_draw();
            }
        })
        .map_err(|e| format!("Failed to register auth channel: {e}"))?;

    // Wall-clock refresh timer synced precisely to minute/second boundaries
    let initial_clock_dur = next_clock_tick_duration(&app.state.config.clock.format);
    loop_handle
        .insert_source(
            Timer::from_duration(initial_clock_dur),
            |_, _, app: &mut LockApp| {
                app.state.refresh_clock();
                app.mark_all_dirty_and_draw();
                TimeoutAction::ToDuration(next_clock_tick_duration(&app.state.config.clock.format))
            },
        )
        .map_err(|e| format!("Failed to register clock timer: {e}"))?;

    // Fallback animation heartbeat (~30ms) to ensure sneaky-peek & unlock timers fire even
    // if a compositor throttles frame callbacks while static
    loop_handle
        .insert_source(
            Timer::from_duration(Duration::from_millis(32)),
            |_, _, app: &mut LockApp| {
                app.step_and_render_if_needed();
                TimeoutAction::ToDuration(Duration::from_millis(32))
            },
        )
        .map_err(|e| format!("Failed to register choreography heartbeat: {e}"))?;

    // Register Wayland socket with calloop
    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle)
        .map_err(|e| format!("Failed to insert WaylandSource into event loop: {e}"))?;

    while !app.exit {
        event_loop
            .dispatch(Some(Duration::from_millis(100)), &mut app)
            .map_err(|e| format!("Wayland event loop error: {e}"))?;

        if app.state.ready_to_unlock && !app.unlocked_cleanly {
            app.complete_unlock(&conn);
            break;
        }
    }

    Ok(())
}

impl LockApp {
    fn open_preview_window(&mut self) -> Result<(), String> {
        let shell = self
            .xdg_shell
            .as_ref()
            .ok_or_else(|| "XdgShell unavailable".to_string())?;
        let surface = self.compositor_state.create_surface(&self.qh);
        let window = shell.create_window(surface, WindowDecorations::RequestServer, &self.qh);
        window.set_title("BarCrab Lock — Preview");
        window.set_app_id("barcrab-lock-preview");
        window.set_min_size(Some((640, 400)));
        window.commit();

        let pool = SlotPool::new(1280 * 720 * 4, &self.shm)
            .map_err(|e| format!("Failed to create preview wl_shm pool: {e}"))?;

        self.surfaces.push(ManagedSurface {
            role: SurfaceRole::PreviewWindow { window },
            width: 1280,
            height: 720,
            scale: 1,
            configured: false,
            frame_pending: false,
            dirty: true,
            pool,
            backdrop: None,
            backdrop_dims: (0, 0),
            raw_capture: None,
        });
        self.primary_surface_idx = 0;
        info!("Opened BarCrab Lock preview window (xdg_toplevel)");
        Ok(())
    }

    fn engage_session_lock(&mut self) -> Result<(), String> {
        let lock_state = self
            .session_lock_state
            .as_ref()
            .ok_or_else(|| "SessionLockState missing".to_string())?;
        let session_lock = lock_state.lock(&self.qh).map_err(|e| {
            format!(
                "Compositor does not support `ext-session-lock-v1` ({e}). Use `--preview` to test in a regular window."
            )
        })?;
        self.session_lock = Some(session_lock);

        let outputs: Vec<wl_output::WlOutput> = self.output_state.outputs().collect();
        for output in outputs {
            self.create_lock_surface_for_output(output);
        }
        self.recompute_primary_surface();
        info!(
            "Requested Wayland ext-session-lock-v1 across {} output(s)",
            self.surfaces.len()
        );
        Ok(())
    }

    fn create_lock_surface_for_output(&mut self, output: wl_output::WlOutput) {
        let Some(ref session_lock) = self.session_lock else {
            return;
        };
        let out_id = output.id().protocol_id();
        if self.surfaces.iter().any(|s| s.output_id() == Some(out_id)) {
            return;
        }

        let info = self.output_state.info(&output);
        let output_name = info
            .as_ref()
            .and_then(|i| i.name.clone())
            .unwrap_or_else(|| format!("output-{out_id}"));
        let scale = info.as_ref().map(|i| i.scale_factor.max(1)).unwrap_or(1);

        let wl_surface = self.compositor_state.create_surface(&self.qh);
        if scale > 1 {
            wl_surface.set_buffer_scale(scale);
        }
        let lock_surface = session_lock.create_lock_surface(wl_surface, &output, &self.qh);

        let Ok(pool) = SlotPool::new(1920 * 1080 * 4, &self.shm) else {
            warn!("Failed to create wl_shm pool for lock surface `{output_name}`");
            return;
        };

        let raw_capture = self.captured_outputs.remove(&out_id);

        self.surfaces.push(ManagedSurface {
            role: SurfaceRole::Lock {
                lock_surface,
                output,
                output_name,
            },
            width: 0,
            height: 0,
            scale,
            configured: false,
            frame_pending: false,
            dirty: true,
            pool,
            backdrop: None,
            backdrop_dims: (0, 0),
            raw_capture,
        });
    }

    fn recompute_primary_surface(&mut self) {
        if self.surfaces.is_empty() {
            self.primary_surface_idx = 0;
            return;
        }
        let pref = self.state.config.general.primary_output.trim();
        if !pref.is_empty() {
            if let Some(idx) = self
                .surfaces
                .iter()
                .position(|s| s.output_name().eq_ignore_ascii_case(pref))
            {
                self.primary_surface_idx = idx;
                return;
            }
        }
        if self.primary_surface_idx >= self.surfaces.len() {
            self.primary_surface_idx = 0;
        }
    }

    /// Best-effort pre-lock desktop screenshot capture via `zwlr_screencopy_manager_v1`.
    fn try_capture_screenshots(
        &mut self,
        globals: &GlobalList,
        event_queue: &mut smithay_client_toolkit::reexports::client::EventQueue<Self>,
    ) {
        let Ok(manager) = globals
            .bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(&self.qh, 1..=3, ())
        else {
            debug!(
                "zwlr_screencopy_manager_v1 not advertised; screenshot_blur falling back to solid"
            );
            return;
        };

        let outputs: Vec<wl_output::WlOutput> = self.output_state.outputs().collect();
        if outputs.is_empty() {
            manager.destroy();
            return;
        }

        let mut frames = Vec::with_capacity(outputs.len());
        self.screencopy_jobs.clear();
        for (idx, out) in outputs.iter().enumerate() {
            self.screencopy_jobs.push(ScreencopyJob {
                output_id: out.id().protocol_id(),
                width: 0,
                height: 0,
                stride: 0,
                format: None,
                y_invert: false,
                pool: None,
                buffer: None,
                byte_len: 0,
                done: false,
                failed: false,
                captured: None,
            });
            let frame = manager.capture_output(0, out, &self.qh, idx);
            frames.push(frame);
        }

        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(420) {
            if event_queue.roundtrip(self).is_err() {
                break;
            }
            if self.screencopy_jobs.iter().all(|j| j.done || j.failed) {
                break;
            }
        }

        for frame in frames {
            frame.destroy();
        }
        manager.destroy();

        for job in self.screencopy_jobs.drain(..) {
            if let Some(pm) = job.captured {
                self.captured_outputs.insert(job.output_id, pm);
            }
        }
        debug!(
            "Captured {} output screenshot(s) for screenshot_blur backdrop",
            self.captured_outputs.len()
        );
    }

    fn complete_unlock(&mut self, conn: &Connection) {
        self.unlocked_cleanly = true;
        self.state.password.clear_and_zeroize();
        if let Some(lock) = self.session_lock.take() {
            info!("Unlocking Wayland session cleanly via unlock_and_destroy");
            lock.unlock();
        }
        // Drop lock surfaces before final roundtrip so compositor releases cleanly
        self.surfaces.clear();
        let _ = conn.flush();
        let _ = conn.roundtrip();
        self.exit = true;
    }

    fn step_state_time(&mut self) -> bool {
        let now = Instant::now();
        let dt = self
            .last_tick
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.001, 0.05))
            .unwrap_or(1.0 / 60.0);
        self.last_tick = Some(now);
        self.state.tick(dt)
    }

    fn mark_all_dirty_and_draw(&mut self) {
        for s in &mut self.surfaces {
            s.dirty = true;
        }
        self.step_and_render_if_needed();
    }

    fn step_and_render_if_needed(&mut self) {
        let animating = self.step_state_time();
        for idx in 0..self.surfaces.len() {
            let is_primary = idx == self.primary_surface_idx;
            let should_draw = self.surfaces[idx].configured
                && !self.surfaces[idx].frame_pending
                && (self.surfaces[idx].dirty || (is_primary && animating));
            if should_draw {
                self.draw_surface(idx, animating);
            }
        }
    }

    fn draw_surface(&mut self, idx: usize, request_next_frame: bool) {
        let Some(surf) = self.surfaces.get(idx) else {
            return;
        };
        if !surf.configured || surf.width == 0 || surf.height == 0 {
            return;
        }

        let is_primary = idx == self.primary_surface_idx;
        let logical_w = surf.width;
        let logical_h = surf.height;
        let scale = surf.scale.max(1);
        let phys_w = logical_w.saturating_mul(scale as u32);
        let phys_h = logical_h.saturating_mul(scale as u32);
        if phys_w == 0 || phys_h == 0 {
            return;
        }

        // Lazily prepare per-surface blurred backdrop if configured (`image` or `screenshot_blur`)
        let need_backdrop = self.surfaces[idx].backdrop_dims != (phys_w, phys_h)
            && (self.surfaces[idx].raw_capture.is_some() || self.static_backdrop_src.is_some());
        if need_backdrop {
            let src = self.surfaces[idx]
                .raw_capture
                .as_ref()
                .or(self.static_backdrop_src.as_ref());
            if let Some(src_pm) = src {
                let prepared = prepare_blurred_backdrop(
                    src_pm,
                    phys_w,
                    phys_h,
                    &self.state.config.background,
                    self.state.colors.background,
                );
                self.surfaces[idx].backdrop = prepared;
                self.surfaces[idx].backdrop_dims = (phys_w, phys_h);
            }
        }

        // Reuse a single scratch Pixmap across frames to keep heap allocations at zero!
        let need_new_scratch = self
            .scratch_pixmap
            .as_ref()
            .is_none_or(|pm| pm.width() != phys_w || pm.height() != phys_h);
        if need_new_scratch {
            self.scratch_pixmap = Pixmap::new(phys_w, phys_h);
        }
        let Some(ref mut pixmap) = self.scratch_pixmap else {
            return;
        };

        self.renderer.render_surface(
            &mut pixmap.as_mut(),
            logical_w as f32,
            logical_h as f32,
            scale,
            &self.state,
            self.surfaces[idx].backdrop.as_ref(),
            is_primary,
        );

        let stride = (phys_w * 4) as i32;
        let surf_mut = &mut self.surfaces[idx];
        let (buffer, canvas) = match surf_mut.pool.create_buffer(
            phys_w as i32,
            phys_h as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                warn!("Failed to allocate lockscreen wl_shm buffer: {err}");
                return;
            }
        };

        blit_pixmap_to_argb8888(pixmap, canvas);

        let wl_surface = surf_mut.wl_surface().clone();
        wl_surface.set_buffer_scale(scale);
        wl_surface.damage_buffer(0, 0, phys_w as i32, phys_h as i32);

        if is_primary && (request_next_frame || self.state.needs_continuous_animation()) {
            wl_surface.frame(&self.qh, FrameCallbackData(wl_surface.clone()));
            surf_mut.frame_pending = true;
        } else {
            surf_mut.frame_pending = false;
        }
        surf_mut.dirty = false;

        if let Err(err) = buffer.attach_to(&wl_surface) {
            warn!("Failed to attach lockscreen wl_shm buffer: {err}");
            return;
        }
        wl_surface.commit();
    }

    fn handle_key_press(&mut self, event: KeyEvent) {
        if !self.state.preview_mode && self.state.in_grace_period() {
            self.state.trigger_grace_unlock();
            self.mark_all_dirty_and_draw();
            return;
        }

        let ks = event.keysym;
        if ks == Keysym::Return || ks == Keysym::KP_Enter {
            if let Some(secret) = self.state.on_submit() {
                self.auth_worker.verify(secret);
                self.mark_all_dirty_and_draw();
            }
            return;
        }
        if ks == Keysym::BackSpace {
            self.state.on_backspace();
            self.mark_all_dirty_and_draw();
            return;
        }
        if ks == Keysym::Escape {
            self.state.on_clear();
            self.mark_all_dirty_and_draw();
            return;
        }
        if self.modifiers.ctrl {
            if ks == Keysym::u || ks == Keysym::U {
                self.state.on_clear();
                self.mark_all_dirty_and_draw();
                return;
            }
            if ks == Keysym::w || ks == Keysym::W {
                self.state.on_delete_word();
                self.mark_all_dirty_and_draw();
                return;
            }
            // Ignore all other Ctrl combinations
            return;
        }
        if self.modifiers.alt || self.modifiers.logo {
            return;
        }

        if let Some(ref utf8) = event.utf8 {
            if !utf8.is_empty() {
                self.state.on_text_input(utf8);
                self.mark_all_dirty_and_draw();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wayland / SCTK 0.21 Handler Implementations
// ---------------------------------------------------------------------------

impl CompositorHandler for LockApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let factor = new_factor.max(1);
        if let Some(idx) = self.surfaces.iter().position(|s| s.wl_surface() == surface) {
            if self.surfaces[idx].scale != factor {
                self.surfaces[idx].scale = factor;
                self.surfaces[idx].dirty = true;
                self.draw_surface(idx, true);
            }
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if let Some(idx) = self.surfaces.iter().position(|s| s.wl_surface() == surface) {
            self.surfaces[idx].frame_pending = false;
            let animating = self.step_state_time();
            if self.surfaces[idx].dirty || (idx == self.primary_surface_idx && animating) {
                self.draw_surface(idx, animating);
            }
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for LockApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        // Security critical: cover hotplugged monitors immediately while locked!
        if self.session_lock.is_some() {
            self.create_lock_surface_for_output(output);
            self.recompute_primary_surface();
        }
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let out_id = output.id().protocol_id();
        if let Some(info) = self.output_state.info(&output) {
            if let Some(idx) = self
                .surfaces
                .iter()
                .position(|s| s.output_id() == Some(out_id))
            {
                let new_scale = info.scale_factor.max(1);
                if let SurfaceRole::Lock {
                    ref mut output_name,
                    ..
                } = self.surfaces[idx].role
                {
                    if let Some(name) = info.name {
                        *output_name = name;
                    }
                }
                if self.surfaces[idx].scale != new_scale {
                    self.surfaces[idx].scale = new_scale;
                    self.surfaces[idx].dirty = true;
                }
            }
            self.recompute_primary_surface();
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let out_id = output.id().protocol_id();
        self.surfaces.retain(|s| s.output_id() != Some(out_id));
        self.recompute_primary_surface();
        self.mark_all_dirty_and_draw();
    }
}

impl SessionLockHandler for LockApp {
    fn locked(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _session_lock: SessionLock) {
        self.lock_acquired = true;
        info!("Wayland session is locked (ext-session-lock-v1 active)");
        self.mark_all_dirty_and_draw();
    }

    fn finished(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _session_lock: SessionLock,
    ) {
        warn!("Compositor sent ext_session_lock_v1.finished; closing lockscreen cleanly");
        self.surfaces.clear();
        self.session_lock = None;
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: SessionLockSurface,
        configure: SessionLockSurfaceConfigure,
        _serial: u32,
    ) {
        if let Some(idx) = self
            .surfaces
            .iter()
            .position(|s| s.wl_surface() == surface.wl_surface())
        {
            self.surfaces[idx].width = configure.new_size.0.max(1);
            self.surfaces[idx].height = configure.new_size.1.max(1);
            self.surfaces[idx].configured = true;
            self.surfaces[idx].dirty = true;
            // Immediately commit the first frame as mandated by ext-session-lock-v1!
            self.draw_surface(idx, true);
        }
    }
}

impl WindowHandler for LockApp {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _window: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        if let Some(idx) = self
            .surfaces
            .iter()
            .position(|s| s.wl_surface() == window.wl_surface())
        {
            let w = configure
                .new_size
                .0
                .map(|v| v.get())
                .unwrap_or(self.surfaces[idx].width.max(1280));
            let h = configure
                .new_size
                .1
                .map(|v| v.get())
                .unwrap_or(self.surfaces[idx].height.max(720));
            self.surfaces[idx].width = w.max(320);
            self.surfaces[idx].height = h.max(240);
            self.surfaces[idx].configured = true;
            self.surfaces[idx].dirty = true;
            self.draw_surface(idx, true);
        }
    }
}

impl SeatHandler for LockApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            match self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(|app: &mut LockApp, _kbd, event| {
                    app.handle_key_press(event);
                }),
            ) {
                Ok(kbd) => self.keyboard = Some(kbd),
                Err(err) => warn!("Failed to initialize xkbcommon keyboard: {err}"),
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            if let Ok(pointer) = self.seat_state.get_pointer(qh, &seat) {
                self.pointer = Some(pointer);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if capability == Capability::Pointer {
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for LockApp {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.handle_key_press(event);
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.handle_key_press(event);
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: RawModifiers,
        _layout: u32,
    ) {
        let caps_changed = self.state.caps_lock != modifiers.caps_lock;
        self.modifiers = modifiers;
        self.state.caps_lock = modifiers.caps_lock;
        if caps_changed {
            self.mark_all_dirty_and_draw();
        }
    }
}

impl PointerHandler for LockApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            match event.kind {
                PointerEventKind::Enter { serial, .. } => {
                    if !self.state.preview_mode && self.state.config.general.hide_cursor {
                        pointer.set_cursor(serial, None, 0, 0);
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if let Some(surf) = self
                        .surfaces
                        .iter()
                        .find(|s| s.wl_surface() == &event.surface)
                    {
                        let w = (surf.width.max(1)) as f32;
                        let h = (surf.height.max(1)) as f32;
                        let nx = ((event.position.0 as f32 / w) * 2.0 - 1.0).clamp(-1.0, 1.0);
                        let ny = ((event.position.1 as f32 / h) * 2.0 - 1.0).clamp(-1.0, 1.0);

                        if !self.state.preview_mode && self.state.in_grace_period() {
                            self.grace_pointer_accum += 1.0;
                            if self.grace_pointer_accum >= 6.0 {
                                self.state.trigger_grace_unlock();
                            }
                        } else {
                            self.state.on_pointer_move(nx, ny);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for LockApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for LockApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

// Raw Dispatch for optional `zwlr_screencopy_manager_v1` screenshot capture
impl Dispatch<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, ()> for LockApp {
    fn event(
        _state: &mut Self,
        _proxy: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        _event: zwlr_screencopy_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, usize> for LockApp {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        job_idx: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(job) = state.screencopy_jobs.get_mut(*job_idx) else {
            return;
        };
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if job.buffer.is_some() {
                    return;
                }
                let WEnum::Value(fmt) = format else {
                    return;
                };
                if !matches!(
                    fmt,
                    wl_shm::Format::Argb8888
                        | wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Abgr8888
                        | wl_shm::Format::Xbgr8888
                ) {
                    return;
                }
                let byte_len = (stride as usize).saturating_mul(height as usize);
                if byte_len == 0 || byte_len > 64 * 1024 * 1024 {
                    job.failed = true;
                    return;
                }
                let Ok(mut pool) = SlotPool::new(byte_len, &state.shm) else {
                    job.failed = true;
                    return;
                };
                let Ok((buf, _canvas)) =
                    pool.create_buffer(width as i32, height as i32, stride as i32, fmt)
                else {
                    job.failed = true;
                    return;
                };
                frame.copy(buf.wl_buffer());
                job.width = width;
                job.height = height;
                job.stride = stride;
                job.format = Some(fmt);
                job.byte_len = byte_len;
                job.buffer = Some(buf);
                job.pool = Some(pool);
            }
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                job.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                if let (Some(fmt), Some(ref mut pool), Some(ref buf)) =
                    (job.format, &mut job.pool, &job.buffer)
                {
                    let is_bgr = matches!(fmt, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888);
                    if let Some(raw) = buf.canvas(pool) {
                        job.captured = pixmap_from_shm_capture(
                            raw,
                            job.width,
                            job.height,
                            job.stride,
                            is_bgr,
                            job.y_invert,
                        );
                    }
                }
                // Release SHM pool immediately after copying out
                job.buffer = None;
                job.pool = None;
                job.done = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                job.buffer = None;
                job.pool = None;
                job.failed = true;
            }
            _ => {}
        }
    }
}

delegate_registry!(LockApp);
delegate_dispatch2!(LockApp);

fn next_clock_tick_duration(clock_format: &str) -> Duration {
    let now = Local::now();
    let needs_seconds = clock_format.contains("%S")
        || clock_format.contains("%T")
        || clock_format.contains("%r")
        || clock_format.contains("%X");
    let nanos = now.nanosecond().min(999_999_999);
    let ms_to_next_sec = ((1_000_000_000 - nanos) / 1_000_000).max(50) as u64;
    if needs_seconds {
        Duration::from_millis(ms_to_next_sec + 10)
    } else {
        let secs_remaining = (59u32.saturating_sub(now.second())) as u64;
        Duration::from_millis(secs_remaining * 1000 + ms_to_next_sec + 25)
    }
}
