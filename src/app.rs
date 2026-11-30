//! Single-threaded `calloop` main loop + `smithay-client-toolkit` Wayland layer-shell host.
//!
//! Enforces:
//! - Zero-idle-redraw (`wl_surface.frame` requested ONLY while animations are moving)
//! - Dynamic `wl_region` input masking (clicks pass through transparent margins)
//! - Accurate `wl_surface.damage_buffer` submission
//! - On-demand CPU/RAM telemetry sampled ONLY while `ExpandedHub` is open

use std::path::PathBuf;
use std::time::{Duration, Instant};

use calloop::channel;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle, RegistrationToken};
use chrono::{Local, Timelike};
use notify::RecommendedWatcher;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::calloop_wayland_source::WaylandSource,
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{
            PointerEvent, PointerEventKind, PointerHandler, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use tracing::{debug, info, warn};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

use crate::audio::AudioController;
use crate::brightness::kbd::{cycle_kbd_level, step_kbd_level};
use crate::brightness::{is_internal_output_name, BrightnessManager};
use crate::compositor::{detect_backend, CompositorBackend};
use crate::config::{load_from_path, spawn_config_watcher, Config};
use crate::dbus::DbusHandle;
use crate::event::{AppEvent, OutputOption};
use crate::ipc::attach_ipc_server;
use crate::ipc::protocol::{
    BrightnessTarget, ControlRequest, DndAction, KbdBacklightAction, ValueChange, VolumeAction,
};
use crate::network::NetworkController;
use crate::render::notch::IntRect;
use crate::render::Renderer;
use crate::state::{
    DragTarget, HitAction, HubTab, InternalBacklightState, KbdBacklightState, NotchMode,
    NotchState, OsdKind,
};
use crate::telemetry::{read_initial_battery, TelemetrySampler};
use crate::wallpaper::WallpaperManager;

/// Entrypoint launching the Wayland layer-shell application and `calloop` event loop.
pub fn run(config_path: PathBuf, config: Config) -> Result<(), String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("Failed to connect to Wayland display: {e}"))?;
    let (globals, mut event_queue) = registry_queue_init::<BarCrabApp>(&conn)
        .map_err(|e| format!("Failed to initialize Wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let compositor_state = CompositorState::bind(&globals, &qh)
        .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|e| format!("zwlr_layer_shell_v1 unavailable: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm unavailable: {e}"))?;

    let (canvas_w, canvas_h) = config.geometry.canvas_size(config.appearance.wing_radius);
    let pool = SlotPool::new((canvas_w * canvas_h * 4 * 2) as usize, &shm)
        .map_err(|e| format!("Failed to allocate wl_shm SlotPool: {e}"))?;

    // Create calloop event loop + unified event channel
    let mut event_loop: EventLoop<BarCrabApp> =
        EventLoop::try_new().map_err(|e| format!("Failed to create calloop EventLoop: {e}"))?;
    let loop_handle = event_loop.handle();
    let (event_tx, event_rx) = channel::channel::<AppEvent>();

    // Start reactive subsystems (all sleeping when idle -> 0.0% CPU)
    let config_watcher = spawn_config_watcher(config_path.clone(), event_tx.clone());
    let compositor_backend = detect_backend(
        config.modules.min_workspaces,
        config.companion.enabled && config.companion.track_cursor,
    );
    compositor_backend.set_target_output(&config.geometry.output);
    compositor_backend.start(event_tx.clone());

    let dbus = DbusHandle::start(&config, event_tx.clone());
    let audio = AudioController::start(event_tx.clone(), config.modules.audio_visualizer);
    let brightness = BrightnessManager::start(&config.brightness, event_tx.clone());
    let network = NetworkController::start(event_tx.clone());
    let wallpaper = WallpaperManager::new();

    let mut telemetry_sampler = TelemetrySampler::new();
    let mut state = NotchState::new(config.clone());
    if state.config.modules.battery {
        state.battery = read_initial_battery();
    }
    if state.config.companion.enabled || state.config.modules.telemetry {
        state.set_telemetry(telemetry_sampler.sample());
    }

    // Create layer surface (initially binding without specific output, then resolving output if needed)
    let output_state = OutputState::new(&globals, &qh);
    let seat_state = SeatState::new(&globals, &qh);
    let registry_state = RegistryState::new(&globals);

    let layer_kind = match config.geometry.layer.to_ascii_lowercase().as_str() {
        "overlay" => Layer::Overlay,
        _ => Layer::Top,
    };

    let surface = compositor_state.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, layer_kind, Some("barcrab"), None);
    let initial_margin = state.surface_left_margin();
    layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    layer.set_margin(0, 0, 0, initial_margin);
    layer.set_size(canvas_w, canvas_h);
    layer.set_exclusive_zone(config.geometry.exclusive_zone);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);

    // Set initial tight input region matching compact notch BEFORE first commit
    let initial_rects = state.current_geometry().input_rects();
    if let Ok(region) = Region::new(&compositor_state) {
        for r in initial_rects {
            region.add(r.x, r.y, r.width, r.height);
        }
        layer
            .wl_surface()
            .set_input_region(Some(region.wl_region()));
    }
    layer.commit();

    let renderer = Renderer::new(canvas_w, canvas_h);

    let mut app = BarCrabApp {
        registry_state,
        seat_state,
        output_state,
        compositor_state,
        layer_shell,
        shm,
        qh: qh.clone(),
        loop_handle: loop_handle.clone(),
        event_tx,

        layer,
        pool,
        pointer: None,
        scale_factor: 1,
        configured: false,
        exit: false,

        state,
        renderer,
        config_path,
        _config_watcher: config_watcher,
        last_self_save: None,
        compositor_backend,
        dbus,
        audio,
        brightness,
        network,
        wallpaper,
        telemetry_sampler,

        frame_pending: false,
        dirty: true,
        last_frame_time: None,
        last_input_rects: Some(initial_rects),
        last_left_margin: initial_margin,
        full_blit_remaining: 2,
        target_output_rebound: config.geometry.output.trim().is_empty(),

        osd_timer: None,
        notif_timer: None,
        hover_open_timer: None,
        hub_close_timer: None,
        telemetry_timer: None,
        companion_question_timer: None,
    };

    // Perform initial Wayland roundtrip so outputs/seats settle cleanly before entering calloop
    let _ = event_queue.roundtrip(&mut app);

    // Populate available monitor outputs and bind configured target monitor if present
    app.refresh_available_outputs();
    app.maybe_rebind_target_output();

    // Register Wayland socket into calloop
    WaylandSource::new(conn, event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| format!("Failed to insert WaylandSource into calloop: {e}"))?;

    // Register unified background worker event channel into calloop
    loop_handle
        .insert_source(event_rx, |event, _, app: &mut BarCrabApp| {
            if let channel::Event::Msg(ev) = event {
                app.handle_app_event(ev);
            }
        })
        .map_err(|e| format!("Failed to register event channel: {e}"))?;

    // Register local Unix socket IPC server (`$XDG_RUNTIME_DIR/barcrab.sock`) directly into calloop
    let _socket_guard = attach_ipc_server(&loop_handle, |app: &mut BarCrabApp, req| {
        app.handle_control_request(req)
    });

    // Register wall-clock aligned timer (fires strictly once per minute unless `%S` is in format)
    let first_tick = next_clock_tick_duration(&app.state.config.modules.clock_format);
    let _ = loop_handle.insert_source(
        Timer::from_duration(first_tick),
        |_, _, app: &mut BarCrabApp| {
            app.state.refresh_clock();
            app.request_redraw();
            TimeoutAction::ToDuration(next_clock_tick_duration(
                &app.state.config.modules.clock_format,
            ))
        },
    );

    // Lightweight 2s CPU/RAM sampler for far-left RAM and far-right CPU edge bars in Idle.
    // Zero unnecessary redraws: only animates/redraws if CPU or RAM load changed by >= 2%.
    let _ = loop_handle.insert_source(
        Timer::from_duration(Duration::from_secs(2)),
        |_, _, app: &mut BarCrabApp| {
            if (app.state.config.modules.telemetry || app.state.config.companion.enabled)
                && app.telemetry_timer.is_none()
            {
                let prev_cpu = app.state.telemetry.cpu_percent;
                let prev_ram = app.state.telemetry.ram_percent;
                let snap = app.telemetry_sampler.sample();
                let changed = (snap.cpu_percent - prev_cpu).abs() >= 2.0
                    || (snap.ram_percent - prev_ram).abs() >= 2.0;
                app.state.telemetry = snap;
                if changed {
                    app.state.sync_telemetry_springs();
                    if matches!(app.state.mode, NotchMode::Idle) {
                        app.request_redraw();
                    }
                }
            }
            TimeoutAction::ToDuration(Duration::from_secs(2))
        },
    );

    // Organic shadow-cat blink timer (randomized 3.6s..7.6s, occasional double-blink across all modes)
    let _ = loop_handle.insert_source(
        Timer::from_duration(Duration::from_millis(4200)),
        |_, _, app: &mut BarCrabApp| {
            if app.state.config.companion.enabled && app.state.config.companion.blink {
                let double = app.state.next_rand_u64().is_multiple_of(5);
                app.state.trigger_blink(double);
                app.request_redraw();
            }
            let next_ms = 3600 + (app.state.next_rand_u64() % 4000);
            TimeoutAction::ToDuration(Duration::from_millis(next_ms))
        },
    );

    // Occasional playful Turkish question timer (never interrupts DND / ExpandedHub / Notifications)
    let first_q_secs = app
        .state
        .config
        .companion
        .question_interval_secs
        .clamp(15, 600);
    let _ = loop_handle.insert_source(
        Timer::from_duration(Duration::from_secs(first_q_secs)),
        |_, _, app: &mut BarCrabApp| {
            if app.state.ask_companion_question(false) {
                app.schedule_companion_question_dismiss();
                app.request_redraw();
            }
            let base = app
                .state
                .config
                .companion
                .question_interval_secs
                .clamp(15, 600);
            let jitter = app.state.next_rand_u64() % 25;
            TimeoutAction::ToDuration(Duration::from_secs(base + jitter))
        },
    );

    info!(
        "BarCrab started (backend={}, canvas={}x{}, exclusive_zone={})",
        app.compositor_backend.name(),
        canvas_w,
        canvas_h,
        app.state.config.geometry.exclusive_zone
    );

    // Main zero-polling single-threaded event loop
    while !app.exit {
        if let Err(err) = event_loop.dispatch(None, &mut app) {
            warn!("calloop dispatch error: {err}");
            break;
        }
    }

    Ok(())
}

struct BarCrabApp {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor_state: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    qh: QueueHandle<Self>,
    loop_handle: LoopHandle<'static, Self>,
    event_tx: channel::Sender<AppEvent>,

    layer: LayerSurface,
    pool: SlotPool,
    pointer: Option<wl_pointer::WlPointer>,
    scale_factor: i32,
    configured: bool,
    exit: bool,

    state: NotchState,
    renderer: Renderer,
    config_path: PathBuf,
    _config_watcher: Option<RecommendedWatcher>,
    last_self_save: Option<Instant>,
    compositor_backend: Box<dyn CompositorBackend>,
    dbus: DbusHandle,
    audio: AudioController,
    brightness: BrightnessManager,
    network: NetworkController,
    wallpaper: WallpaperManager,
    telemetry_sampler: TelemetrySampler,

    // Zero-idle-redraw & damage state
    frame_pending: bool,
    dirty: bool,
    last_frame_time: Option<Instant>,
    last_input_rects: Option<[IntRect; 2]>,
    last_left_margin: i32,
    full_blit_remaining: u8,
    target_output_rebound: bool,

    // Managed one-shot / conditional calloop timer tokens
    osd_timer: Option<RegistrationToken>,
    notif_timer: Option<RegistrationToken>,
    hover_open_timer: Option<RegistrationToken>,
    hub_close_timer: Option<RegistrationToken>,
    telemetry_timer: Option<RegistrationToken>,
    companion_question_timer: Option<RegistrationToken>,
}

impl BarCrabApp {
    fn sync_active_output_width(&mut self, preferred_output: Option<&wl_output::WlOutput>) {
        let mut resolved_w: Option<u32> = None;
        if let Some(out) = preferred_output {
            if let Some(info) = self.output_state.info(out) {
                if let Some((w, _)) = info.logical_size.filter(|(w, _)| *w > 0) {
                    resolved_w = Some(w as u32);
                } else if let Some(mode) = info.modes.iter().find(|m| m.current) {
                    let s = info.scale_factor.max(1);
                    resolved_w = Some((mode.dimensions.0 / s).max(320) as u32);
                }
            }
        }
        if resolved_w.is_none() {
            let target = self.state.config.geometry.output.trim();
            let chosen = if !target.is_empty() {
                self.state
                    .available_outputs
                    .iter()
                    .find(|o| o.name == target)
                    .or_else(|| self.state.available_outputs.first())
            } else {
                self.state
                    .available_outputs
                    .iter()
                    .find(|o| o.name == self.state.focused_output)
                    .or_else(|| self.state.available_outputs.first())
            };
            if let Some(opt) = chosen {
                if opt.width > 0 {
                    resolved_w = Some(opt.width as u32);
                }
            }
        }
        if let Some(w) = resolved_w {
            let prev = self.state.output_width;
            self.state.set_output_width(w, true);
            if (self.state.output_width - prev).abs() >= 1.0 {
                let margin = self.state.surface_left_margin();
                if margin != self.last_left_margin {
                    self.layer.set_margin(0, 0, 0, margin);
                    self.last_left_margin = margin;
                }
                self.request_redraw();
            }
        }
    }

    fn refresh_available_outputs(&mut self) {
        let mut list: Vec<OutputOption> = self
            .output_state
            .outputs()
            .filter_map(|out| {
                let info = self.output_state.info(&out)?;
                let name = info.name.filter(|n| !n.trim().is_empty())?;
                let (w, h) = info.logical_size.unwrap_or_else(|| {
                    let s = info.scale_factor.max(1);
                    info.modes
                        .iter()
                        .find(|m| m.current)
                        .map(|m| (m.dimensions.0 / s, m.dimensions.1 / s))
                        .unwrap_or((1920, 1080))
                });
                Some(OutputOption {
                    name,
                    description: info.description.unwrap_or_default(),
                    width: w,
                    height: h,
                })
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        if self.state.available_outputs != list {
            self.state.available_outputs = list;
            if matches!(self.state.mode, NotchMode::ExpandedHub)
                && self.state.hub_tab == HubTab::Settings
            {
                self.request_redraw();
            }
        }
        self.sync_active_output_width(None);
    }

    fn maybe_rebind_target_output(&mut self) {
        if self.target_output_rebound {
            return;
        }
        let target = self.state.config.geometry.output.trim().to_string();
        if target.is_empty() {
            self.target_output_rebound = true;
            return;
        }
        if self.rebind_output(&target) {
            self.target_output_rebound = true;
        }
    }

    /// Live-rebind the Wayland `zwlr_layer_shell_v1` surface onto `output_name`
    /// (`""` = compositor default / Auto) without restarting BarCrab.
    fn rebind_output(&mut self, output_name: &str) -> bool {
        let target = output_name.trim();
        let matched = if target.is_empty() {
            None
        } else {
            let found = self.output_state.outputs().find(|out| {
                self.output_state
                    .info(out)
                    .and_then(|i| i.name)
                    .is_some_and(|n| n == target)
            });
            if found.is_none() {
                warn!("Requested monitor `{target}` is not currently connected");
                return false;
            }
            found
        };

        if target.is_empty() {
            info!("Binding BarCrab layer surface to compositor default monitor (Auto)");
        } else {
            info!("Binding BarCrab layer surface to monitor `{target}`");
        }
        if let Some(ref out) = matched {
            if let Some(info) = self.output_state.info(out) {
                if let Some((w, _)) = info.logical_size.filter(|(w, _)| *w > 0) {
                    self.state.set_output_width(w as u32, true);
                }
            }
        }
        let layer_kind = match self
            .state
            .config
            .geometry
            .layer
            .to_ascii_lowercase()
            .as_str()
        {
            "overlay" => Layer::Overlay,
            _ => Layer::Top,
        };
        let surface = self.compositor_state.create_surface(&self.qh);
        let new_layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            layer_kind,
            Some("barcrab"),
            matched.as_ref(),
        );
        let margin = self.state.surface_left_margin();
        new_layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        new_layer.set_margin(0, 0, 0, margin);
        new_layer.set_size(self.state.canvas_width, self.state.canvas_height);
        new_layer.set_exclusive_zone(self.state.config.geometry.exclusive_zone);
        new_layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        if self.scale_factor > 1 {
            new_layer.wl_surface().set_buffer_scale(self.scale_factor);
        }
        self.layer = new_layer;
        self.last_left_margin = margin;
        self.last_input_rects = None;
        self.update_input_region();
        self.configured = false;
        self.frame_pending = false;
        self.full_blit_remaining = 2;
        self.layer.commit();
        self.compositor_backend.set_target_output(target);
        true
    }

    fn schedule_companion_question_dismiss(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.companion_question_timer);
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(4800)),
            |_, _, app: &mut BarCrabApp| {
                app.companion_question_timer = None;
                if app.state.dismiss_companion_question() {
                    app.request_redraw();
                }
                TimeoutAction::Drop
            },
        ) {
            self.companion_question_timer = Some(tok);
        }
    }

    /// Schedule a redraw if configured and no Wayland frame callback is currently in flight.
    fn request_redraw(&mut self) {
        self.dirty = true;
        if self.configured && !self.frame_pending {
            self.draw_frame();
        }
    }

    /// Update Wayland `wl_region` input mask ONLY when the logical silhouette bounds changed.
    fn update_input_region(&mut self) {
        let rects = self.state.current_geometry().input_rects();
        if self.last_input_rects == Some(rects) {
            return;
        }
        if let Ok(region) = Region::new(&self.compositor_state) {
            for r in rects {
                region.add(r.x, r.y, r.width, r.height);
            }
            self.layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
            self.last_input_rects = Some(rects);
        }
    }

    /// Render a single frame into double-buffered `wl_shm`, update input mask + damage +
    /// horizontal dodge margin, and request `wl_surface.frame` ONLY while animations move.
    fn draw_frame(&mut self) {
        if !self.configured {
            return;
        }
        self.dirty = false;

        let now = Instant::now();
        let dt = self
            .last_frame_time
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.001, 0.05))
            .unwrap_or(1.0 / 60.0);

        let animating = self.state.tick_animations(dt);

        let scale = self.scale_factor.max(1);
        let buf_w = (self.state.canvas_width * scale as u32) as i32;
        let buf_h = (self.state.canvas_height * scale as u32) as i32;
        let stride = buf_w * 4;

        let (damage_rect, blit_rect) = self.renderer.render(&mut self.state, scale);

        let (buffer, canvas) =
            match self
                .pool
                .create_buffer(buf_w, buf_h, stride, wl_shm::Format::Argb8888)
            {
                Ok(pair) => pair,
                Err(err) => {
                    warn!("Failed to allocate wl_shm buffer: {err}");
                    return;
                }
            };

        let full_damage = if self.full_blit_remaining > 0 {
            self.full_blit_remaining -= 1;
            true
        } else {
            false
        };
        self.renderer.blit_to_argb8888(canvas, blit_rect);

        // Atomically sync horizontal layer-shell left margin & dynamic click-through input region
        let left_margin = self.state.surface_left_margin();
        if left_margin != self.last_left_margin {
            self.layer.set_margin(0, 0, 0, left_margin);
            self.last_left_margin = left_margin;
        }
        self.update_input_region();

        let wl_surface = self.layer.wl_surface();
        wl_surface.set_buffer_scale(scale);

        // Submit accurate buffer damage region (keeps compositor overhead minimal)
        let submit_damage = if full_damage {
            IntRect::new(0, 0, buf_w, buf_h)
        } else {
            damage_rect
        };
        if !submit_damage.is_empty() {
            wl_surface.damage_buffer(
                submit_damage.x,
                submit_damage.y,
                submit_damage.width,
                submit_damage.height,
            );
        }

        // ZERO IDLE REDRAW: request frame callback strictly while animations are moving!
        if animating || self.state.needs_animation_frame() {
            wl_surface.frame(&self.qh, FrameCallbackData(wl_surface.clone()));
            self.frame_pending = true;
            self.last_frame_time = Some(now);
        } else {
            self.frame_pending = false;
            self.last_frame_time = None;
        }

        if let Err(err) = buffer.attach_to(wl_surface) {
            warn!("Failed to attach wl_shm buffer: {err}");
            return;
        }
        self.layer.commit();
    }

    fn cancel_timer(loop_handle: &LoopHandle<'static, Self>, slot: &mut Option<RegistrationToken>) {
        if let Some(tok) = slot.take() {
            loop_handle.remove(tok);
        }
    }

    fn enter_expanded_hub(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.hub_close_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.osd_timer);

        self.state.set_mode(NotchMode::ExpandedHub);

        // Refresh active tab's lazy data on demand (zero background polling in idle)
        match self.state.hub_tab {
            HubTab::Network => self.network.refresh(false),
            HubTab::Settings => {
                if self.state.wallpapers.is_empty() {
                    self.wallpaper.scan_directory(
                        self.state.config.wallpaper.directory.clone(),
                        self.event_tx.clone(),
                    );
                }
            }
            HubTab::Calendar => self.state.calendar_reset_today(),
            HubTab::Alerts => self.state.mark_notifications_read(),
            HubTab::Controls => {}
        }

        // Sample CPU, RAM & live network speed at 1 Hz while ExpandedHub is open
        if (self.state.config.modules.telemetry || self.state.config.modules.network)
            && self.telemetry_timer.is_none()
        {
            self.state.set_telemetry(self.telemetry_sampler.sample());
            let res = self.loop_handle.insert_source(
                Timer::from_duration(Duration::from_secs(1)),
                |_, _, app: &mut BarCrabApp| {
                    if !matches!(app.state.mode, NotchMode::ExpandedHub) {
                        app.telemetry_timer = None;
                        return TimeoutAction::Drop;
                    }
                    app.state.set_telemetry(app.telemetry_sampler.sample());
                    app.request_redraw();
                    TimeoutAction::ToDuration(Duration::from_secs(1))
                },
            );
            if let Ok(tok) = res {
                self.telemetry_timer = Some(tok);
            }
        }
        self.request_redraw();
    }

    fn select_hub_tab(&mut self, tab: HubTab) {
        self.state.set_hub_tab(tab);
        match tab {
            HubTab::Network => self.network.refresh(false),
            HubTab::Settings => {
                self.wallpaper.scan_directory(
                    self.state.config.wallpaper.directory.clone(),
                    self.event_tx.clone(),
                );
            }
            HubTab::Calendar | HubTab::Alerts | HubTab::Controls => {}
        }
        self.state.sync_spring_targets();
        self.request_redraw();
    }

    fn persist_config(&mut self) {
        self.last_self_save = Some(Instant::now());
        if let Err(err) = self.state.config.save_to_path(&self.config_path) {
            warn!(
                "Failed to persist settings to {}: {err}",
                self.config_path.display()
            );
        }
    }

    fn leave_expanded_hub(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.hub_close_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.telemetry_timer);
        self.telemetry_sampler.reset();
        self.state.drag_target = None;

        if self.state.active_notification.is_some() {
            self.state.set_mode(NotchMode::Notification);
            self.schedule_notification_timer();
        } else {
            self.state.set_mode(NotchMode::Idle);
        }
        self.request_redraw();
    }

    fn schedule_osd_dismiss(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.osd_timer);
        let timeout = Duration::from_millis(self.state.config.modules.osd_timeout_ms.max(400));
        if let Ok(token) = self.loop_handle.insert_source(
            Timer::from_duration(timeout),
            |_, _, app: &mut BarCrabApp| {
                app.osd_timer = None;
                if matches!(app.state.mode, NotchMode::TransientOsd(_)) {
                    if app.state.active_notification.is_some() {
                        app.state.set_mode(NotchMode::Notification);
                        app.schedule_notification_timer();
                    } else {
                        app.state.set_mode(NotchMode::Idle);
                    }
                    app.request_redraw();
                }
                TimeoutAction::Drop
            },
        ) {
            self.osd_timer = Some(token);
        }
    }

    fn schedule_notification_timer(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.notif_timer);
        if self.state.pointer_inside {
            return;
        }
        let Some(dur) = self
            .state
            .notification_remaining_on_pause
            .take()
            .or(self.state.notification_duration)
        else {
            return;
        };
        if let Ok(token) = self.loop_handle.insert_source(
            Timer::from_duration(dur),
            |_, _, app: &mut BarCrabApp| {
                app.notif_timer = None;
                if matches!(app.state.mode, NotchMode::Notification) && !app.state.pointer_inside {
                    if let Some(id) = app.state.dismiss_active_notification() {
                        app.dbus.notification_closed(id, 1); // reason 1 = expired
                    }
                    if app.state.active_notification.is_some() {
                        app.schedule_notification_timer();
                    }
                    app.request_redraw();
                }
                TimeoutAction::Drop
            },
        ) {
            self.notif_timer = Some(token);
        }
    }

    fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::ConfigReloaded(cfg) => {
                // Skip redundant reload immediately triggered by our own Settings panel save
                if self
                    .last_self_save
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
                {
                    return;
                }
                let prev_output = self.state.config.geometry.output.trim().to_string();
                let next_output = cfg.geometry.output.trim().to_string();
                self.brightness.update_config(&cfg.brightness);
                self.layer.set_exclusive_zone(cfg.geometry.exclusive_zone);
                self.state.apply_config(*cfg);
                if prev_output != next_output {
                    self.rebind_output(&next_output);
                }
                self.request_redraw();
            }
            AppEvent::WorkspacesUpdated(workspaces) => {
                self.state.workspaces = workspaces;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::ActiveWindowChanged(title) => {
                self.state.active_window = title;
                if matches!(self.state.mode, NotchMode::ExpandedHub) {
                    self.request_redraw();
                }
            }
            AppEvent::FocusedOutputChanged(output) => {
                self.state.focused_output = output;
            }
            AppEvent::CursorMoved { norm_x, norm_y } => {
                if self.state.config.companion.enabled && self.state.config.companion.track_cursor {
                    // Convert monitor-normalized [-1, 1] cursor X into monitor logical X,
                    // then compute gaze relative to the bar's live horizontal screen position
                    // so eyes track accurately whether docked Center, Left, or Right.
                    let out_w = self.state.output_width.max(320.0);
                    let cursor_screen_x = (norm_x.clamp(-1.0, 1.0) * 0.5 + 0.5) * out_w;
                    let rel_x = ((cursor_screen_x - self.state.springs.pos_x.current)
                        / (out_w * 0.42).max(160.0))
                    .clamp(-1.0, 1.0);
                    self.state.set_eye_look(rel_x, norm_y);
                    self.request_redraw();
                }
            }
            AppEvent::AudioChanged {
                volume,
                muted,
                mic_muted,
                sink_label,
                available,
                show_osd,
            } => {
                self.state.audio_available = available;
                self.state.audio_volume = volume;
                self.state.audio_muted = muted;
                self.state.audio_mic_muted = mic_muted;
                if !sink_label.is_empty() {
                    self.state.audio_sink_label = sink_label;
                }
                self.state
                    .springs
                    .volume
                    .set_target((volume as f32 / 100.0).clamp(0.0, 1.0));
                if show_osd && self.state.config.modules.audio {
                    if self.state.trigger_osd(OsdKind::Audio { volume, muted }) {
                        self.schedule_osd_dismiss();
                    }
                } else {
                    self.state.sync_spring_targets();
                }
                self.request_redraw();
            }
            AppEvent::AudioSpectrum { bands, active } => {
                if self.state.config.modules.audio_visualizer {
                    self.state.update_audio_spectrum(bands, active);
                    if matches!(self.state.mode, NotchMode::Idle)
                        || (matches!(self.state.mode, NotchMode::ExpandedHub)
                            && self.state.hub_tab == HubTab::Controls
                            && self.state.media.active)
                    {
                        self.request_redraw();
                    }
                }
            }
            AppEvent::MediaChanged(media) => {
                self.state
                    .springs
                    .media_progress
                    .set_target(media.progress());
                self.state.media = media;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::TrayUpdated(items) => {
                self.state.tray_items = items;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::NotificationReceived(item) => {
                if self.state.push_notification(item) {
                    if matches!(self.state.mode, NotchMode::Notification) {
                        self.schedule_notification_timer();
                    }
                } else {
                    // Popup suppressed by DND: history still updated -> refresh unread badge
                    self.state.sync_spring_targets();
                }
                self.request_redraw();
            }
            AppEvent::NotificationClosedByClient(id) => {
                if self.state.close_notification_by_id(id) {
                    self.request_redraw();
                }
            }
            AppEvent::InternalBrightnessChanged {
                device,
                percent,
                raw,
                max,
                show_osd,
            } => {
                self.state.internal_backlight = Some(InternalBacklightState {
                    device,
                    percent,
                    raw,
                    max,
                });
                self.state
                    .springs
                    .internal_brightness
                    .set_target((percent as f32 / 100.0).clamp(0.0, 1.0));
                if show_osd && self.state.config.brightness.enable_internal {
                    if self
                        .state
                        .trigger_osd(OsdKind::InternalBrightness { percent })
                    {
                        self.schedule_osd_dismiss();
                    }
                } else {
                    self.state.sync_spring_targets();
                }
                self.request_redraw();
            }
            AppEvent::ExternalDisplaysDiscovered(displays) => {
                for d in &displays {
                    self.state.springs.set_external_target(
                        d.bus,
                        d.brightness,
                        &self.state.config.clone(),
                    );
                }
                self.state.external_displays = displays;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::KbdBacklightChanged {
                level,
                max,
                show_osd,
            } => {
                let kbd = KbdBacklightState { level, max };
                self.state.kbd_backlight = Some(kbd);
                self.state
                    .springs
                    .kbd_backlight
                    .set_target(kbd.normalized());
                if show_osd && self.state.config.brightness.enable_kbd_backlight {
                    if self
                        .state
                        .trigger_osd(OsdKind::KeyboardBacklight { level, max })
                    {
                        self.schedule_osd_dismiss();
                    }
                } else {
                    self.state.sync_spring_targets();
                }
                self.request_redraw();
            }
            AppEvent::BatteryChanged(bat) => {
                self.state.battery = bat;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::NetworkUpdated(net) => {
                self.state.network = net;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::WallpapersLoaded { directory, files } => {
                self.state.wallpaper_dir = directory;
                self.state.wallpapers = files;
                self.state.wallpaper_page = 0;
                self.request_redraw();
            }
            AppEvent::WallpaperApplied { path, status } => {
                self.state.config.wallpaper.current = path;
                self.state.wallpaper_status = status;
                self.persist_config();
                self.request_redraw();
            }
        }
    }

    fn apply_internal_brightness(&mut self, new_percent: u8, show_osd: bool) -> bool {
        let pct = new_percent.clamp(1, 100);
        let Some(ref mut internal) = self.state.internal_backlight else {
            return false;
        };
        internal.percent = pct;
        self.state
            .springs
            .internal_brightness
            .set_target(pct as f32 / 100.0);
        self.brightness.set_internal_percent(pct, &self.dbus);
        if show_osd
            && self
                .state
                .trigger_osd(OsdKind::InternalBrightness { percent: pct })
        {
            self.schedule_osd_dismiss();
        }
        self.request_redraw();
        true
    }

    fn apply_external_brightness(
        &mut self,
        bus: Option<u8>,
        change: ValueChange,
        show_osd: bool,
    ) -> Result<String, String> {
        if self.state.external_displays.is_empty() {
            return Err("No external DDC/CI displays detected".into());
        }
        let idx = match bus {
            Some(target_bus) => self
                .state
                .external_displays
                .iter()
                .position(|d| d.bus == target_bus)
                .ok_or_else(|| format!("External display on bus {target_bus} not found"))?,
            None => 0,
        };

        let cur = self.state.external_displays[idx].brightness;
        let next = match change {
            ValueChange::Delta(d) => (cur as i32 + d).clamp(0, 100) as u8,
            ValueChange::Set(v) => v.min(100) as u8,
        };
        let target_bus = self.state.external_displays[idx].bus;
        let name = self.state.external_displays[idx].name.clone();

        // Optimistic immediate spring & OSD update while ddcutil worker debounces/coalesces I2C write!
        self.state.external_displays[idx].brightness = next;
        let cfg_clone = self.state.config.clone();
        self.state
            .springs
            .set_external_target(target_bus, next, &cfg_clone);
        self.brightness.set_external_percent(target_bus, next);

        if show_osd
            && self.state.trigger_osd(OsdKind::ExternalBrightness {
                bus: target_bus,
                name: name.clone(),
                percent: next,
            })
        {
            self.schedule_osd_dismiss();
        }
        self.request_redraw();
        Ok(format!(
            "{{\"ok\":true,\"bus\":{target_bus},\"brightness\":{next}}}"
        ))
    }

    fn apply_kbd_backlight(&mut self, new_level: u32, show_osd: bool) -> Result<String, String> {
        let Some(ref mut kbd) = self.state.kbd_backlight else {
            return Err("No keyboard backlight detected".into());
        };
        let clamped = new_level.min(kbd.max);
        kbd.level = clamped;
        let max = kbd.max;
        let norm = kbd.normalized();
        self.state.springs.kbd_backlight.set_target(norm);
        self.brightness.set_kbd_level(clamped, &self.dbus);

        if show_osd
            && self.state.trigger_osd(OsdKind::KeyboardBacklight {
                level: clamped,
                max,
            })
        {
            self.schedule_osd_dismiss();
        }
        self.request_redraw();
        Ok(format!("{{\"ok\":true,\"level\":{clamped},\"max\":{max}}}"))
    }

    fn apply_volume(&mut self, new_percent: u8, show_osd: bool) {
        let pct = new_percent.min(150);
        self.state.audio_available = true;
        self.state.audio_volume = pct;
        self.state.audio_muted = false;
        self.state
            .springs
            .volume
            .set_target((pct as f32 / 100.0).clamp(0.0, 1.0));
        self.audio.set_volume(pct);
        if show_osd
            && self.state.trigger_osd(OsdKind::Audio {
                volume: pct,
                muted: false,
            })
        {
            self.schedule_osd_dismiss();
        }
        self.request_redraw();
    }

    fn handle_control_request(&mut self, req: ControlRequest) -> String {
        match req {
            ControlRequest::ToggleHub => {
                if matches!(self.state.mode, NotchMode::ExpandedHub) {
                    self.leave_expanded_hub();
                    "{\"ok\":true,\"mode\":\"idle\"}".into()
                } else {
                    self.enter_expanded_hub();
                    "{\"ok\":true,\"mode\":\"expanded-hub\"}".into()
                }
            }
            ControlRequest::OpenNetwork => {
                self.state.hub_tab = HubTab::Network;
                self.enter_expanded_hub();
                "{\"ok\":true,\"tab\":\"network\"}".into()
            }
            ControlRequest::OpenCalendar => {
                self.state.hub_tab = HubTab::Calendar;
                self.enter_expanded_hub();
                "{\"ok\":true,\"tab\":\"calendar\"}".into()
            }
            ControlRequest::OpenNotifications => {
                self.state.hub_tab = HubTab::Alerts;
                self.enter_expanded_hub();
                format!(
                    "{{\"ok\":true,\"tab\":\"alerts\",\"history\":{}}}",
                    self.state.notification_history.len()
                )
            }
            ControlRequest::ClearNotifications => {
                let n = self.state.notification_history.len();
                self.state.clear_notification_history();
                self.request_redraw();
                format!("{{\"ok\":true,\"cleared\":{n}}}")
            }
            ControlRequest::OpenSettings => {
                self.state.hub_tab = HubTab::Settings;
                self.enter_expanded_hub();
                "{\"ok\":true,\"tab\":\"settings\"}".into()
            }
            ControlRequest::SetOutput { output } => {
                let target = output.trim().to_string();
                if self.rebind_output(&target) {
                    self.state.config.geometry.output = target.clone();
                    self.persist_config();
                    self.request_redraw();
                    serde_json::json!({
                        "ok": true,
                        "output": if target.is_empty() { "auto" } else { target.as_str() }
                    })
                    .to_string()
                } else {
                    let avail: Vec<&str> = self
                        .state
                        .available_outputs
                        .iter()
                        .map(|o| o.name.as_str())
                        .collect();
                    serde_json::json!({
                        "ok": false,
                        "error": format!("monitor `{target}` not found"),
                        "available_outputs": avail
                    })
                    .to_string()
                }
            }
            ControlRequest::PokeCompanion => {
                if self.state.ask_companion_question(true) {
                    self.schedule_companion_question_dismiss();
                    self.request_redraw();
                    serde_json::json!({
                        "ok": true,
                        "question": self.state.companion_question
                    })
                    .to_string()
                } else {
                    "{\"ok\":false,\"error\":\"companion disabled\"}".into()
                }
            }
            ControlRequest::Dodge { action } => {
                Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                let pos = self.state.apply_dodge_action(action);
                self.request_redraw();
                serde_json::json!({
                    "ok": true,
                    "dock_pos": pos.as_str()
                })
                .to_string()
            }
            ControlRequest::Brightness { target, change } => {
                let resolved = match target {
                    BrightnessTarget::Internal => BrightnessTarget::Internal,
                    BrightnessTarget::External { bus } => BrightnessTarget::External { bus },
                    BrightnessTarget::Auto => {
                        let has_internal = self.state.internal_backlight.is_some();
                        let has_external = !self.state.external_displays.is_empty();
                        if !self.state.focused_output.is_empty() {
                            if is_internal_output_name(&self.state.focused_output) && has_internal {
                                BrightnessTarget::Internal
                            } else if !is_internal_output_name(&self.state.focused_output)
                                && has_external
                            {
                                BrightnessTarget::External { bus: None }
                            } else if has_internal {
                                BrightnessTarget::Internal
                            } else {
                                BrightnessTarget::External { bus: None }
                            }
                        } else if self
                            .state
                            .config
                            .brightness
                            .auto_default
                            .eq_ignore_ascii_case("external")
                            && has_external
                        {
                            BrightnessTarget::External { bus: None }
                        } else if has_internal {
                            BrightnessTarget::Internal
                        } else {
                            BrightnessTarget::External { bus: None }
                        }
                    }
                };

                match resolved {
                    BrightnessTarget::Internal => {
                        let Some(cur) = self.state.internal_backlight.as_ref().map(|b| b.percent)
                        else {
                            return "{\"ok\":false,\"error\":\"no internal backlight found\"}"
                                .into();
                        };
                        let next = match change {
                            ValueChange::Delta(d) => (cur as i32 + d).clamp(1, 100) as u8,
                            ValueChange::Set(v) => v.clamp(1, 100) as u8,
                        };
                        self.apply_internal_brightness(next, true);
                        format!("{{\"ok\":true,\"target\":\"internal\",\"brightness\":{next}}}")
                    }
                    BrightnessTarget::External { bus } => {
                        match self.apply_external_brightness(bus, change, true) {
                            Ok(s) => s,
                            Err(e) => format!("{{\"ok\":false,\"error\":\"{e}\"}}"),
                        }
                    }
                    BrightnessTarget::Auto => unreachable!(),
                }
            }
            ControlRequest::KbdBacklight { action } => {
                let Some(kbd) = self.state.kbd_backlight else {
                    return "{\"ok\":false,\"error\":\"no keyboard backlight found\"}".into();
                };
                let target_lvl = match action {
                    KbdBacklightAction::Delta(d) => step_kbd_level(kbd.level, kbd.max, d),
                    KbdBacklightAction::Set(v) => v.min(kbd.max),
                    KbdBacklightAction::Cycle => cycle_kbd_level(kbd.level, kbd.max),
                };
                match self.apply_kbd_backlight(target_lvl, true) {
                    Ok(s) => s,
                    Err(e) => format!("{{\"ok\":false,\"error\":\"{e}\"}}"),
                }
            }
            ControlRequest::Volume { action } => match action {
                VolumeAction::ToggleMute => {
                    self.state.audio_muted = !self.state.audio_muted;
                    self.audio.toggle_mute();
                    if self.state.trigger_osd(OsdKind::Audio {
                        volume: self.state.audio_volume,
                        muted: self.state.audio_muted,
                    }) {
                        self.schedule_osd_dismiss();
                    }
                    self.request_redraw();
                    format!("{{\"ok\":true,\"muted\":{}}}", self.state.audio_muted)
                }
                VolumeAction::ToggleMicMute => {
                    self.state.audio_mic_muted = !self.state.audio_mic_muted;
                    self.audio.toggle_mic_mute();
                    self.request_redraw();
                    format!(
                        "{{\"ok\":true,\"mic_muted\":{}}}",
                        self.state.audio_mic_muted
                    )
                }
                VolumeAction::CycleSink => {
                    self.audio.cycle_sink();
                    "{\"ok\":true,\"cycled_sink\":true}".into()
                }
                VolumeAction::Delta(d) => {
                    let next = (self.state.audio_volume as i32 + d).clamp(0, 150) as u8;
                    self.apply_volume(next, true);
                    format!("{{\"ok\":true,\"volume\":{next}}}")
                }
                VolumeAction::Set(v) => {
                    self.apply_volume(v, true);
                    format!("{{\"ok\":true,\"volume\":{v}}}")
                }
            },
            ControlRequest::Dnd { action } => {
                self.state.dnd = match action {
                    DndAction::Toggle => !self.state.dnd,
                    DndAction::On => true,
                    DndAction::Off => false,
                };
                self.state.sync_spring_targets();
                self.request_redraw();
                format!("{{\"ok\":true,\"dnd\":{}}}", self.state.dnd)
            }
            ControlRequest::Reload => match load_from_path(&self.config_path) {
                Ok(cfg) => {
                    self.brightness.update_config(&cfg.brightness);
                    self.layer.set_exclusive_zone(cfg.geometry.exclusive_zone);
                    self.state.apply_config(cfg);
                    self.request_redraw();
                    "{\"ok\":true,\"reloaded\":true}".into()
                }
                Err(err) => format!("{{\"ok\":false,\"error\":\"{err}\"}}"),
            },
            ControlRequest::Status => {
                let mode_str = match self.state.mode {
                    NotchMode::Idle => "idle",
                    NotchMode::ExpandedHub => "expanded-hub",
                    NotchMode::Notification => "notification",
                    NotchMode::TransientOsd(_) => "osd",
                };
                let externals: Vec<serde_json::Value> = self
                    .state
                    .external_displays
                    .iter()
                    .map(|d| {
                        serde_json::json!({
                            "bus": d.bus,
                            "name": d.name,
                            "brightness": d.brightness
                        })
                    })
                    .collect();
                let outputs: Vec<&str> = self
                    .state
                    .available_outputs
                    .iter()
                    .map(|o| o.name.as_str())
                    .collect();
                serde_json::json!({
                    "ok": true,
                    "backend": self.compositor_backend.name(),
                    "mode": mode_str,
                    "dock_pos": self.state.dock_pos.as_str(),
                    "output_width": self.state.output_width.round() as u32,
                    "selected_output": if self.state.config.geometry.output.is_empty() { "auto" } else { self.state.config.geometry.output.as_str() },
                    "available_outputs": outputs,
                    "focused_output": self.state.focused_output,
                    "dnd": self.state.dnd,
                    "companion_enabled": self.state.config.companion.enabled,
                    "audio_spectrum_active": self.state.audio_spectrum_active,
                    "tray_items_count": self.state.tray_items.len(),
                    "unread_notifications": self.state.unread_notification_count(),
                    "notification_history_count": self.state.notification_history.len(),
                    "audio": {
                        "available": self.state.audio_available,
                        "volume": self.state.audio_volume,
                        "muted": self.state.audio_muted,
                        "mic_muted": self.state.audio_mic_muted,
                        "sink": self.state.audio_sink_label
                    },
                    "network": {
                        "connected": self.state.network.connected,
                        "name": self.state.network.active_name,
                        "ip": self.state.network.ip_addr,
                        "wifi_enabled": self.state.network.wifi_enabled,
                        "bluetooth_enabled": self.state.network.bluetooth_enabled
                    },
                    "internal_brightness": self.state.internal_backlight.as_ref().map(|b| serde_json::json!({
                        "device": b.device,
                        "percent": b.percent,
                        "raw": b.raw,
                        "max": b.max
                    })),
                    "external_displays": externals,
                    "kbd_backlight": self.state.kbd_backlight.map(|k| serde_json::json!({"level": k.level, "max": k.max}))
                })
                .to_string()
            }
        }
    }

    fn apply_slider_drag(&mut self, drag: DragTarget, px: f32) {
        match drag {
            DragTarget::Audio { x, w } => {
                let frac = ((px - x) / w.max(1.0)).clamp(0.0, 1.0);
                let pct = (frac * 100.0).round() as u8;
                if pct != self.state.audio_volume || self.state.audio_muted {
                    self.apply_volume(pct, false);
                }
            }
            DragTarget::InternalBrightness { x, w } => {
                let frac = ((px - x) / w.max(1.0)).clamp(0.01, 1.0);
                let pct = (frac * 100.0).round().clamp(1.0, 100.0) as u8;
                if self.state.internal_backlight.as_ref().map(|b| b.percent) != Some(pct) {
                    self.apply_internal_brightness(pct, false);
                }
            }
            DragTarget::ExternalBrightness { bus, x, w } => {
                let frac = ((px - x) / w.max(1.0)).clamp(0.0, 1.0);
                let pct = (frac * 100.0).round() as u8;
                let cur = self
                    .state
                    .external_displays
                    .iter()
                    .find(|d| d.bus == bus)
                    .map(|d| d.brightness);
                if cur != Some(pct) {
                    let _ = self.apply_external_brightness(
                        Some(bus),
                        ValueChange::Set(pct as u32),
                        false,
                    );
                }
            }
            DragTarget::KbdBacklight { x, w } => {
                if let Some(kbd) = self.state.kbd_backlight {
                    let frac = ((px - x) / w.max(1.0)).clamp(0.0, 1.0);
                    let lvl = (frac * kbd.max as f32).round() as u32;
                    if lvl != kbd.level {
                        let _ = self.apply_kbd_backlight(lvl, false);
                    }
                }
            }
            DragTarget::AccentHue { x, w } => {
                let hue = ((px - x) / w.max(1.0)).clamp(0.0, 1.0);
                self.state.set_accent_from_hue(hue);
                self.request_redraw();
            }
            DragTarget::BgOpacity { x, w } => {
                let frac = ((px - x) / w.max(1.0)).clamp(0.0, 1.0);
                let opacity = 0.45 + frac * 0.55;
                self.state.set_background_opacity(opacity);
                self.request_redraw();
            }
        }
    }
}

impl CompositorHandler for BarCrabApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let factor = new_factor.max(1);
        if self.scale_factor != factor {
            debug!("Surface scale factor changed to {factor}x");
            self.scale_factor = factor;
            self.layer.wl_surface().set_buffer_scale(factor);
            self.full_blit_remaining = 2;
            self.request_redraw();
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
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        self.frame_pending = false;
        if self.dirty || self.state.needs_animation_frame() {
            self.draw_frame();
        } else {
            // Animation settled — stop requesting frame callbacks (0.0% idle CPU)
            self.last_frame_time = None;
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        self.sync_active_output_width(Some(output));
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

impl OutputHandler for BarCrabApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.refresh_available_outputs();
        self.maybe_rebind_target_output();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.refresh_available_outputs();
        self.maybe_rebind_target_output();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.refresh_available_outputs();
    }
}

impl LayerShellHandler for BarCrabApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if configure.new_size.0 > 0 && configure.new_size.1 > 0 {
            self.state.canvas_width = configure.new_size.0;
            self.state.canvas_height = configure.new_size.1;
        }
        self.configured = true;
        self.full_blit_remaining = 2;
        self.request_redraw();
    }
}

impl SeatHandler for BarCrabApp {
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
        if capability == Capability::Pointer {
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for BarCrabApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            let (px, py) = (event.position.0 as f32, event.position.1 as f32);
            self.state.pointer_pos = (px, py);

            match event.kind {
                PointerEventKind::Enter { .. } => {
                    self.state.pointer_inside = true;
                    Self::cancel_timer(&self.loop_handle, &mut self.hub_close_timer);

                    // Hover pauses notification auto-dismiss!
                    if matches!(self.state.mode, NotchMode::Notification) {
                        Self::cancel_timer(&self.loop_handle, &mut self.notif_timer);
                        if let (Some(total), Some(shown)) = (
                            self.state.notification_duration,
                            self.state.notification_shown_at,
                        ) {
                            let rem = total.saturating_sub(shown.elapsed());
                            self.state.notification_remaining_on_pause =
                                Some(rem.max(Duration::from_millis(600)));
                        }
                    }

                    // Hover dwell opens Expanded Hub in Idle (if enabled)
                    if matches!(self.state.mode, NotchMode::Idle)
                        && self.state.config.geometry.hover_opens_hub
                    {
                        let delay =
                            Duration::from_millis(self.state.config.geometry.hover_open_delay_ms);
                        Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                        if delay.is_zero() {
                            self.enter_expanded_hub();
                        } else if let Ok(tok) = self.loop_handle.insert_source(
                            Timer::from_duration(delay),
                            |_, _, app: &mut BarCrabApp| {
                                app.hover_open_timer = None;
                                if app.state.pointer_inside
                                    && matches!(app.state.mode, NotchMode::Idle)
                                {
                                    app.enter_expanded_hub();
                                }
                                TimeoutAction::Drop
                            },
                        ) {
                            self.hover_open_timer = Some(tok);
                        }
                    }

                    self.state.hovered_action = self.state.hit_test(px, py);
                    self.state.sync_spring_targets();
                    self.request_redraw();
                }
                PointerEventKind::Leave { .. } => {
                    self.state.pointer_inside = false;
                    self.state.hovered_action = None;
                    Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);

                    if matches!(self.state.mode, NotchMode::Notification) {
                        self.state.notification_shown_at = Some(Instant::now());
                        self.schedule_notification_timer();
                    }

                    if matches!(self.state.mode, NotchMode::ExpandedHub)
                        && self.state.drag_target.is_none()
                    {
                        let delay =
                            Duration::from_millis(self.state.config.geometry.hub_close_delay_ms);
                        Self::cancel_timer(&self.loop_handle, &mut self.hub_close_timer);
                        if let Ok(tok) = self.loop_handle.insert_source(
                            Timer::from_duration(delay),
                            |_, _, app: &mut BarCrabApp| {
                                app.hub_close_timer = None;
                                if !app.state.pointer_inside
                                    && app.state.drag_target.is_none()
                                    && matches!(app.state.mode, NotchMode::ExpandedHub)
                                {
                                    app.leave_expanded_hub();
                                }
                                TimeoutAction::Drop
                            },
                        ) {
                            self.hub_close_timer = Some(tok);
                        }
                    }

                    self.state.sync_spring_targets();
                    self.request_redraw();
                }
                PointerEventKind::Motion { .. } => {
                    if self.state.config.companion.enabled
                        && self.state.config.companion.track_cursor
                        && matches!(self.state.mode, NotchMode::Idle | NotchMode::ExpandedHub)
                    {
                        let geom = self.state.current_geometry();
                        let norm_x =
                            ((px - geom.center_x) / (geom.width * 0.45).max(1.0)).clamp(-1.0, 1.0);
                        let norm_y = (py / (geom.height * 1.4).max(1.0)).clamp(0.0, 1.0);
                        self.state.set_eye_look(norm_x, norm_y);
                        self.request_redraw();
                    }
                    if let Some(drag) = self.state.drag_target {
                        self.apply_slider_drag(drag, px);
                    } else {
                        let new_hov = self.state.hit_test(px, py);
                        if new_hov != self.state.hovered_action {
                            self.state.hovered_action = new_hov;
                            self.request_redraw();
                        }
                    }
                }
                PointerEventKind::Press { button, .. } => {
                    let hit = self.state.hit_test(px, py);
                    if button == BTN_RIGHT {
                        if let Some(HitAction::TrayItem(idx)) = hit {
                            if let Some(item) = self.state.tray_items.get(idx).cloned() {
                                self.dbus.tray_action(
                                    item.bus_name,
                                    item.object_path,
                                    "ContextMenu",
                                    px.round() as i32,
                                    py.round() as i32,
                                );
                            }
                            continue;
                        }
                        if matches!(self.state.mode, NotchMode::Notification) {
                            Self::cancel_timer(&self.loop_handle, &mut self.notif_timer);
                            if let Some(id) = self.state.dismiss_active_notification() {
                                self.dbus.notification_closed(id, 2); // reason 2 = dismissed by user
                            }
                            if self.state.active_notification.is_some() {
                                self.schedule_notification_timer();
                            }
                            self.request_redraw();
                        } else {
                            // Right-click horizontal dodge: collapse ExpandedHub if open and slide away
                            // so the underlying window controls/tabs become immediately clickable.
                            Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                            if matches!(self.state.mode, NotchMode::ExpandedHub) {
                                self.leave_expanded_hub();
                            }
                            self.state.trigger_right_click_dodge(px);
                            self.request_redraw();
                        }
                        continue;
                    }

                    if button == BTN_MIDDLE {
                        if let Some(HitAction::TrayItem(idx)) = hit {
                            if let Some(item) = self.state.tray_items.get(idx).cloned() {
                                self.dbus.tray_action(
                                    item.bus_name,
                                    item.object_path,
                                    "SecondaryActivate",
                                    px.round() as i32,
                                    py.round() as i32,
                                );
                            }
                        }
                        continue;
                    }

                    if button != BTN_LEFT {
                        continue;
                    }

                    match hit {
                        Some(HitAction::Workspace(id)) => {
                            self.compositor_backend.focus_workspace(id);
                        }
                        Some(HitAction::SelectTab(tab)) => {
                            self.select_hub_tab(tab);
                        }
                        Some(HitAction::ToggleDnd) => {
                            self.state.dnd = !self.state.dnd;
                            self.state.sync_spring_targets();
                            self.request_redraw();
                        }
                        Some(HitAction::MediaPrev) => self.dbus.media_previous(),
                        Some(HitAction::MediaPlayPause) => self.dbus.media_play_pause(),
                        Some(HitAction::MediaNext) => self.dbus.media_next(),
                        Some(HitAction::AudioMute) => {
                            self.state.audio_muted = !self.state.audio_muted;
                            self.audio.toggle_mute();
                            self.request_redraw();
                        }
                        Some(HitAction::AudioMicMute) => {
                            self.state.audio_mic_muted = !self.state.audio_mic_muted;
                            self.audio.toggle_mic_mute();
                            self.request_redraw();
                        }
                        Some(HitAction::AudioCycleSink) => {
                            self.audio.cycle_sink();
                        }
                        Some(HitAction::AudioSlider { x, w }) => {
                            let drag = DragTarget::Audio { x, w };
                            self.state.drag_target = Some(drag);
                            self.apply_slider_drag(drag, px);
                        }
                        Some(HitAction::InternalBrightnessSlider { x, w }) => {
                            let drag = DragTarget::InternalBrightness { x, w };
                            self.state.drag_target = Some(drag);
                            self.apply_slider_drag(drag, px);
                        }
                        Some(HitAction::ExternalBrightnessSlider { bus, x, w }) => {
                            let drag = DragTarget::ExternalBrightness { bus, x, w };
                            self.state.drag_target = Some(drag);
                            self.apply_slider_drag(drag, px);
                        }
                        Some(HitAction::KbdBacklightSlider { x, w }) => {
                            let drag = DragTarget::KbdBacklight { x, w };
                            self.state.drag_target = Some(drag);
                            self.apply_slider_drag(drag, px);
                        }
                        Some(HitAction::KbdBacklightLevel { level }) => {
                            let _ = self.apply_kbd_backlight(level, false);
                        }
                        Some(HitAction::WifiToggle) => {
                            let next = !self.state.network.wifi_enabled;
                            self.state.network.wifi_enabled = next;
                            self.network.set_wifi_enabled(next);
                            self.request_redraw();
                        }
                        Some(HitAction::BluetoothToggle) => {
                            let next = !self.state.network.bluetooth_enabled;
                            self.state.network.bluetooth_enabled = next;
                            self.network.set_bluetooth_enabled(next);
                            self.request_redraw();
                        }
                        Some(HitAction::WifiRescan) => {
                            self.network.refresh(true);
                        }
                        Some(HitAction::WifiConnect(idx)) => {
                            if let Some(net) = self.state.network.wifi_networks.get(idx).cloned() {
                                if net.in_use {
                                    self.network
                                        .disconnect_device(self.state.network.device.clone());
                                } else {
                                    self.network.connect_wifi(net.ssid);
                                }
                            }
                        }
                        Some(HitAction::ApplyThemePreset(idx)) => {
                            self.state.apply_theme_preset(idx);
                            self.persist_config();
                            self.request_redraw();
                        }
                        Some(HitAction::SelectAccentSwatch(idx)) => {
                            self.state.apply_accent_swatch(idx);
                            self.persist_config();
                            self.request_redraw();
                        }
                        Some(HitAction::AccentHueSlider { x, w }) => {
                            let drag = DragTarget::AccentHue { x, w };
                            self.state.drag_target = Some(drag);
                            self.apply_slider_drag(drag, px);
                        }
                        Some(HitAction::BgOpacitySlider { x, w }) => {
                            let drag = DragTarget::BgOpacity { x, w };
                            self.state.drag_target = Some(drag);
                            self.apply_slider_drag(drag, px);
                        }
                        Some(HitAction::SetAnimPreset(preset)) => {
                            self.state.config.animation.preset = preset;
                            self.state.config.animation.stiffness = None;
                            self.state.config.animation.damping = None;
                            self.state.springs.apply_config_params(&self.state.config);
                            self.persist_config();
                            self.request_redraw();
                        }
                        Some(HitAction::SelectOutput(opt_idx)) => {
                            let target = match opt_idx {
                                None => String::new(),
                                Some(idx) => self
                                    .state
                                    .available_outputs
                                    .get(idx)
                                    .map(|o| o.name.clone())
                                    .unwrap_or_default(),
                            };
                            if self.rebind_output(&target) {
                                self.state.config.geometry.output = target;
                                self.persist_config();
                                self.request_redraw();
                            }
                        }
                        Some(HitAction::ToggleCompanion) => {
                            let next = !self.state.config.companion.enabled;
                            self.state.config.companion.enabled = next;
                            if !next {
                                Self::cancel_timer(
                                    &self.loop_handle,
                                    &mut self.companion_question_timer,
                                );
                                self.state.dismiss_companion_question();
                            }
                            self.state.sync_spring_targets();
                            self.persist_config();
                            self.request_redraw();
                        }
                        Some(HitAction::PokeCompanion) => {
                            Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                            if self.state.poke_companion() {
                                if self.state.companion_question.is_some() {
                                    self.schedule_companion_question_dismiss();
                                }
                                self.request_redraw();
                            }
                        }
                        Some(HitAction::DismissQuestion) => {
                            Self::cancel_timer(
                                &self.loop_handle,
                                &mut self.companion_question_timer,
                            );
                            if self.state.dismiss_companion_question() {
                                self.request_redraw();
                            }
                        }
                        Some(HitAction::TelemetryBar { .. }) => {
                            Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                            self.state.hub_tab = HubTab::Controls;
                            self.enter_expanded_hub();
                        }
                        Some(HitAction::TrayItem(idx)) => {
                            Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                            if let Some(item) = self.state.tray_items.get(idx).cloned() {
                                let method = if item.item_is_menu {
                                    "ContextMenu"
                                } else {
                                    "Activate"
                                };
                                self.dbus.tray_action(
                                    item.bus_name,
                                    item.object_path,
                                    method,
                                    px.round() as i32,
                                    py.round() as i32,
                                );
                            }
                        }
                        Some(HitAction::WallpaperPrev) => {
                            if !self.state.wallpapers.is_empty() {
                                let pages = self.state.wallpapers.len().div_ceil(3);
                                self.state.wallpaper_page = if self.state.wallpaper_page == 0 {
                                    pages.saturating_sub(1)
                                } else {
                                    self.state.wallpaper_page - 1
                                };
                                self.request_redraw();
                            }
                        }
                        Some(HitAction::WallpaperNext) => {
                            if !self.state.wallpapers.is_empty() {
                                let pages = self.state.wallpapers.len().div_ceil(3);
                                self.state.wallpaper_page =
                                    (self.state.wallpaper_page + 1) % pages.max(1);
                                self.request_redraw();
                            }
                        }
                        Some(HitAction::WallpaperBrowse) => {
                            self.wallpaper.pick_file_dialog(
                                self.state.wallpaper_dir.clone(),
                                self.state.config.wallpaper.command.clone(),
                                self.event_tx.clone(),
                            );
                        }
                        Some(HitAction::WallpaperSelect(idx)) => {
                            if let Some(path) = self.state.wallpapers.get(idx).cloned() {
                                self.state.wallpaper_status = "Applying…".into();
                                self.wallpaper.apply(
                                    path,
                                    self.state.config.wallpaper.command.clone(),
                                    self.event_tx.clone(),
                                );
                                self.request_redraw();
                            }
                        }
                        Some(HitAction::CalendarPrevMonth) => {
                            self.state.calendar_prev_month();
                            self.request_redraw();
                        }
                        Some(HitAction::CalendarNextMonth) => {
                            self.state.calendar_next_month();
                            self.request_redraw();
                        }
                        Some(HitAction::CalendarToday) => {
                            self.state.calendar_reset_today();
                            self.request_redraw();
                        }
                        Some(HitAction::HistoryPrevPage) => {
                            self.state.history_prev_page();
                            self.request_redraw();
                        }
                        Some(HitAction::HistoryNextPage) => {
                            self.state.history_next_page();
                            self.request_redraw();
                        }
                        Some(HitAction::HistoryDismiss(idx)) => {
                            self.state.remove_history_item(idx);
                            self.request_redraw();
                        }
                        Some(HitAction::HistoryClearAll) => {
                            self.state.clear_notification_history();
                            self.request_redraw();
                        }
                        Some(HitAction::NotificationPrimary) => {
                            Self::cancel_timer(&self.loop_handle, &mut self.notif_timer);
                            let has_default = self
                                .state
                                .active_notification
                                .as_ref()
                                .is_some_and(|n| n.has_default_action);
                            if let Some(id) = self.state.dismiss_active_notification() {
                                if has_default {
                                    self.dbus.notification_action(id, "default");
                                }
                                self.dbus.notification_closed(id, 2);
                            }
                            if self.state.active_notification.is_some() {
                                self.schedule_notification_timer();
                            }
                            self.request_redraw();
                        }
                        None => {
                            if matches!(
                                self.state.mode,
                                NotchMode::Idle | NotchMode::TransientOsd(_)
                            ) {
                                self.enter_expanded_hub();
                            }
                        }
                    }
                }
                PointerEventKind::Release { .. } => {
                    if let Some(ended) = self.state.drag_target.take() {
                        if matches!(
                            ended,
                            DragTarget::AccentHue { .. } | DragTarget::BgOpacity { .. }
                        ) {
                            self.persist_config();
                        }
                        self.request_redraw();
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta_dir = if vertical.discrete != 0 {
                        if vertical.discrete < 0 {
                            1
                        } else {
                            -1
                        }
                    } else if vertical.absolute.abs() > 0.1 {
                        if vertical.absolute < 0.0 {
                            1
                        } else {
                            -1
                        }
                    } else {
                        0
                    };
                    if delta_dir == 0 {
                        continue;
                    }

                    // Context-aware wheel scroll: over a brightness slider adjusts that slider;
                    // anywhere else on the notch adjusts audio volume!
                    match self.state.hit_test(px, py) {
                        Some(HitAction::InternalBrightnessSlider { .. }) => {
                            if let Some(cur) =
                                self.state.internal_backlight.as_ref().map(|b| b.percent)
                            {
                                let step = self.state.config.brightness.ddcutil_step.max(1);
                                let next = (cur as i32 + delta_dir * step).clamp(1, 100) as u8;
                                self.apply_internal_brightness(next, false);
                            }
                        }
                        Some(HitAction::ExternalBrightnessSlider { bus, .. }) => {
                            let step = self.state.config.brightness.ddcutil_step.max(1);
                            let _ = self.apply_external_brightness(
                                Some(bus),
                                ValueChange::Delta(delta_dir * step),
                                false,
                            );
                        }
                        Some(HitAction::KbdBacklightLevel { .. })
                        | Some(HitAction::KbdBacklightSlider { .. }) => {
                            if let Some(kbd) = self.state.kbd_backlight {
                                let next = step_kbd_level(kbd.level, kbd.max, delta_dir);
                                let _ = self.apply_kbd_backlight(next, false);
                            }
                        }
                        _ => {
                            let step = self.state.config.modules.audio_step.max(1);
                            let next = (self.state.audio_volume as i32 + delta_dir * step)
                                .clamp(0, 150) as u8;
                            self.apply_volume(next, true);
                        }
                    }
                }
            }
        }
    }
}

impl ShmHandler for BarCrabApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for BarCrabApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(BarCrabApp);
delegate_dispatch2!(BarCrabApp);

/// Compute exact duration until the next wall-clock minute (or second if `%S`/`%T` is shown).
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
