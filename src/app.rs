//! Single-threaded `calloop` main loop + `smithay-client-toolkit` Wayland layer-shell host.
//!
//! Enforces:
//! - Zero-idle-redraw (`wl_surface.frame` requested ONLY while animations are moving)
//! - Dynamic `wl_region` input masking (clicks pass through transparent margins)
//! - Accurate `wl_surface.damage_buffer` submission
//! - On-demand CPU/RAM telemetry sampled ONLY while `ExpandedHub` is open

#[path = "app_wallpaper.rs"]
mod app_wallpaper;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use calloop::channel;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle, RegistrationToken};
use chrono::{Local, Timelike};
use notify::RecommendedWatcher;
use smithay_client_toolkit::reexports::protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};
use smithay_client_toolkit::reexports::protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1, zwp_idle_inhibitor_v1,
};
use smithay_client_toolkit::reexports::protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::calloop_wayland_source::WaylandSource,
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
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
    globals::{registry_queue_init, GlobalList},
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, Proxy, QueueHandle,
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
    BrightnessTarget, ClipboardAction, ControlRequest, DndAction, DodgeAction, KbdBacklightAction,
    SwitchAction, TimerAction, ValueChange, VolumeAction,
};
use crate::launcher::desktop;
use crate::launcher::{CommandId, LauncherAction, LauncherTab, PowerAction};
use crate::network::NetworkController;
use crate::render::notch::IntRect;
use crate::render::Renderer;
use crate::state::{
    AlbumArt, CaffeineState, DragTarget, HitAction, HubTab, InternalBacklightState,
    KbdBacklightState, NotchMode, NotchState, OsdKind, TimerKind, TimerState,
};
use crate::telemetry::{read_initial_battery, TelemetrySampler};
use crate::wallpaper::WallpaperManager;

/// Entrypoint launching the Wayland layer-shell application and `calloop` event loop.
pub fn run(config_path: PathBuf, config: Config) -> Result<(), String> {
    // Large buffers (album art, wallpaper frames) always get their own mmap and go back to
    // the kernel on free. Without this glibc raises the threshold after the first big free
    // and keeps freed frames resident in a thread arena.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: plain allocator tuning call, made once before any other thread starts.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
    }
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
    // Optional protocols: caffeine (idle inhibit) + clipboard ring (ext / wlr data-control)
    let idle_inhibit_mgr: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let data_control = if config.tools.clipboard {
        DataControlManager::bind(&globals, &qh)
    } else {
        None
    };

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
    let initial_rects = state.current_geometry().input_rects().to_vec();
    if let Ok(region) = Region::new(&compositor_state) {
        for r in &initial_rects {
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
        tray_menu_timer: None,
        persist_timer: None,
        pending_tray_menu: None,
        dodge_timer: None,
        notif_timer: None,
        hover_open_timer: None,
        hub_close_timer: None,
        telemetry_timer: None,
        companion_question_timer: None,

        keyboard: None,
        modifiers: Modifiers::default(),
        seat: None,
        idle_inhibit_mgr,
        idle_inhibitor: None,
        data_control,
        data_device: None,
        clip_source: None,
        caffeine_timer: None,
        timer_tick: None,
        power_timer: None,
        mood_timer: None,
        art_requested: String::new(),
        bound_output: String::new(),
        mirrors: Vec::new(),
        wall: Default::default(),
        synthetic_notif_id: 0xB0C0_0000,
    };

    // Chameleon: derive the palette from the remembered wallpaper at startup
    if app.state.config.tools.chameleon {
        app.request_chameleon_palette();
    }

    // Perform initial Wayland roundtrip so outputs/seats settle cleanly before entering calloop
    let _ = event_queue.roundtrip(&mut app);

    // Seats bound at startup don't go through `new_seat`; grab one for the clipboard ring
    // (data-control works even on seats without keyboard/pointer capabilities).
    if app.seat.is_none() {
        app.seat = app.seat_state.seats().next();
    }
    app.ensure_data_device();

    // Populate available monitor outputs and bind configured target monitor if present
    app.refresh_available_outputs();
    app.maybe_rebind_target_output();

    // Built-in wallpaper engine: one background surface per monitor + optional slideshow
    app.wall_sync_surfaces();
    app.wall_schedule_slideshow();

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
    last_input_rects: Option<Vec<IntRect>>,
    last_left_margin: i32,
    full_blit_remaining: u8,
    target_output_rebound: bool,

    // Managed one-shot / conditional calloop timer tokens
    osd_timer: Option<RegistrationToken>,
    dodge_timer: Option<RegistrationToken>,
    notif_timer: Option<RegistrationToken>,
    hover_open_timer: Option<RegistrationToken>,
    hub_close_timer: Option<RegistrationToken>,
    tray_menu_timer: Option<RegistrationToken>,
    persist_timer: Option<RegistrationToken>,
    /// Tray item (service, x, y) whose DBusMenu was requested and is still loading.
    pending_tray_menu: Option<(String, f32, f32)>,
    telemetry_timer: Option<RegistrationToken>,
    companion_question_timer: Option<RegistrationToken>,

    // Spotlight keyboard (focus only while the launcher is open)
    keyboard: Option<wl_keyboard::WlKeyboard>,
    modifiers: Modifiers,
    seat: Option<wl_seat::WlSeat>,

    // Caffeine (zwp_idle_inhibit_manager_v1) + clipboard ring (data-control)
    idle_inhibit_mgr: Option<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1>,
    idle_inhibitor: Option<zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1>,
    data_control: Option<DataControlManager>,
    data_device: Option<DataControlDevice>,
    clip_source: Option<DataControlSource>,

    caffeine_timer: Option<RegistrationToken>,
    timer_tick: Option<RegistrationToken>,
    power_timer: Option<RegistrationToken>,
    mood_timer: Option<RegistrationToken>,
    art_requested: String,
    /// Connector name the primary surface is currently bound to (for `output = "follow"`).
    bound_output: String,
    /// Extra mirrored notch surfaces for `output = "all"`.
    mirrors: Vec<MirrorSurface>,
    /// Built-in wallpaper engine (background layer surface per monitor).
    wall: app_wallpaper::WallEngine,
    synthetic_notif_id: u32,
}

/// A mirrored notch on another monitor (`output = "all"`): same pixels, own margin.
struct MirrorSurface {
    layer: LayerSurface,
    name: String,
    width: u32,
    configured: bool,
    last_margin: i32,
    last_input: Vec<IntRect>,
    /// Own tiny pool + a single reusable buffer: a mirror never grows memory, it just
    /// skips a frame while the compositor still holds its buffer.
    pool: Option<SlotPool>,
    buffer: Option<(smithay_client_toolkit::shm::slot::Buffer, i32, i32)>,
    dirty: bool,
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
            let cfg_target = self.state.config.geometry.output.trim();
            let target = if matches!(cfg_target, "follow" | "all") {
                self.bound_output.as_str()
            } else {
                cfg_target
            };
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
        if matches!(target.as_str(), "follow" | "all") {
            if !self.state.available_outputs.is_empty() {
                self.target_output_rebound = true;
                self.apply_output_mode();
            }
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
        self.bound_output = target.to_string();
        // The idle inhibitor is tied to a surface: move it to the new one.
        if self.state.caffeine.is_some() {
            if let Some(old) = self.idle_inhibitor.take() {
                old.destroy();
            }
            if let Some(mgr) = self.idle_inhibit_mgr.clone() {
                self.idle_inhibitor =
                    Some(mgr.create_inhibitor(self.layer.wl_surface(), &self.qh, ()));
            }
        }
        if self.output_mode() == "all" {
            self.rebuild_mirrors();
        }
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

    /// Logical input rectangles: the shell silhouette plus hanging crab appendages.
    fn current_input_rects(&self) -> Vec<IntRect> {
        let mut rects = self.state.current_geometry().input_rects().to_vec();
        for r in &self.state.appendage_rects {
            rects.push(IntRect::new(
                r.x.floor() as i32,
                r.y.floor().max(0.0) as i32,
                r.w.ceil().max(1.0) as i32,
                r.h.ceil().max(1.0) as i32,
            ));
        }
        rects
    }

    /// Update Wayland `wl_region` input mask ONLY when the logical silhouette bounds changed.
    fn update_input_region(&mut self) {
        let rects = self.current_input_rects();
        if self.last_input_rects.as_ref() == Some(&rects) {
            return;
        }
        if let Ok(region) = Region::new(&self.compositor_state) {
            for r in &rects {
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
        // (Also one more frame if a mirror skipped this one because its buffer was busy.)
        if animating || self.state.needs_animation_frame() || self.state.hub_animating {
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
        self.draw_mirrors(buf_w, buf_h, scale);
        // A mirror skipped this frame (buffer still busy): retry shortly, once.
        if !self.frame_pending && self.mirrors.iter().any(|m| m.configured && m.dirty) {
            let _ = self.loop_handle.insert_source(
                Timer::from_duration(Duration::from_millis(24)),
                |_, _, app: &mut BarCrabApp| {
                    app.request_redraw();
                    TimeoutAction::Drop
                },
            );
        }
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

    /// Arm (or re-arm) the auto-return of a dodged notch. The timer re-checks once per
    /// second only while the return is paused, and is dropped as soon as nothing is pending.
    fn schedule_dodge_return(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.dodge_timer);
        let Some(first) = self.state.dodge_return_check(Instant::now()) else {
            return;
        };
        if let Ok(token) = self.loop_handle.insert_source(
            Timer::from_duration(
                first.clamp(Duration::from_millis(50), Duration::from_millis(250)),
            ),
            |_, _, app: &mut BarCrabApp| match app.state.dodge_return_check(Instant::now()) {
                None => {
                    app.dodge_timer = None;
                    TimeoutAction::Drop
                }
                Some(d) if d.is_zero() => {
                    app.dodge_timer = None;
                    app.state
                        .set_dock_pos(crate::state::BarHorizontalPos::Center);
                    app.request_redraw();
                    TimeoutAction::Drop
                }
                Some(d) => {
                    // Countdown running: tick the hairline 4×/s; paused: re-check each second.
                    if app
                        .state
                        .dodge_return_remaining(Instant::now())
                        .unwrap_or(0.0)
                        > 0.0
                    {
                        app.request_redraw();
                        TimeoutAction::ToDuration(d.min(Duration::from_millis(250)))
                    } else {
                        TimeoutAction::ToDuration(d)
                    }
                }
            },
        ) {
            self.dodge_timer = Some(token);
        }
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
                let chameleon_was = self.state.config.tools.chameleon;
                let wall_was = self.wall_signature();
                let slideshow_was = self.state.config.wallpaper.slideshow_minutes;
                self.state.apply_config(*cfg);
                self.schedule_dodge_return();
                if self.wall_signature() != wall_was {
                    self.wall_invalidate();
                }
                if self.state.config.wallpaper.slideshow_minutes != slideshow_was {
                    self.wall_schedule_slideshow();
                }
                if prev_output != next_output {
                    if matches!(next_output.as_str(), "follow" | "all") {
                        self.apply_output_mode();
                    } else {
                        self.destroy_mirrors();
                        self.rebind_output(&next_output);
                    }
                }
                if self.state.config.tools.chameleon {
                    if chameleon_was {
                        self.apply_chameleon_colors();
                    } else {
                        self.request_chameleon_palette();
                    }
                } else if chameleon_was {
                    self.state.chameleon = None;
                    self.state.clear_chameleon();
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
                self.state.focused_output = output.clone();
                if self.output_mode() == "follow"
                    && !output.is_empty()
                    && output != self.bound_output
                    && !matches!(self.state.mode, NotchMode::Launcher)
                {
                    // Pop the notch out of the old monitor and drop it into the new one.
                    if self.rebind_output(&output) {
                        self.state.springs.height.snap(6.0);
                        self.state.springs.compact_opacity.snap(0.0);
                        self.state.sync_spring_targets();
                        self.request_redraw();
                    }
                }
            }
            AppEvent::CursorMoved {
                norm_x,
                norm_y,
                local_x,
                local_y,
            } => {
                self.state.global_cursor = Some((local_x, local_y));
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
                let url = if media.active {
                    media.art_url.clone()
                } else {
                    String::new()
                };
                self.request_album_art(&url);
                self.state.media = media;
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::TrayUpdated(items) => {
                self.state.tray_items = items;
                let gone =
                    self.state.tray_menu.as_ref().is_some_and(|m| {
                        !self.state.tray_items.iter().any(|t| t.service == m.service)
                    });
                if gone {
                    self.close_tray_menu();
                }
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            AppEvent::TrayMenuLoaded { service, root } => {
                self.open_tray_menu(service, root);
            }
            AppEvent::TrayMenuFailed { service } => {
                if let Some((pending, x, y)) = self.pending_tray_menu.take() {
                    if pending == service {
                        if let Some(item) =
                            self.state.tray_items.iter().find(|t| t.service == service)
                        {
                            self.dbus.tray_action(
                                item.bus_name.clone(),
                                item.object_path.clone(),
                                "ContextMenu",
                                x.round() as i32,
                                y.round() as i32,
                            );
                        }
                    }
                }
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
                // Empty folder but a wallpaper is set: offer the images next to it instead.
                if files.is_empty() {
                    let current =
                        crate::wallpaper::expand_tilde(&self.state.config.wallpaper.current);
                    if let Some(parent) = current.parent().filter(|p| p.is_dir()) {
                        if parent.to_string_lossy() != directory.as_str() {
                            self.wallpaper.scan_directory(
                                parent.to_string_lossy().to_string(),
                                self.event_tx.clone(),
                            );
                            return;
                        }
                    }
                }
                self.state.wallpaper_dir = directory;
                self.state.wallpapers = files;
                self.state.wallpaper_page = 0;
                if self.state.hub_tab == HubTab::Settings {
                    self.request_wallpaper_thumbs();
                }
                self.request_redraw();
            }
            AppEvent::WallpaperThumb {
                path,
                width,
                height,
                bgra,
            } => {
                if let Some(hub) = self.renderer.hub.as_mut() {
                    hub.put_thumb(path, width, height, &bgra);
                }
                self.request_redraw();
            }
            AppEvent::WallpaperFrame {
                output,
                path,
                generation,
                frame,
            } => {
                self.wall_frame_ready(output, path, generation, frame);
            }
            AppEvent::WallpaperPicked { path } => {
                self.set_wallpaper(PathBuf::from(path));
            }
            AppEvent::WallpaperApplied { path, status } => {
                self.state.config.wallpaper.current = path;
                self.state.wallpaper_status = status;
                self.persist_config();
                if self.state.config.tools.chameleon {
                    self.request_chameleon_palette();
                }
                self.request_redraw();
            }
            AppEvent::AppsScanned(apps) => {
                info!("Spotlight indexed {} applications", apps.len());
                self.state.launcher.apps = apps;
                self.state.launcher.apps_loaded = true;
                self.state.launcher.apps_loading = false;
                self.state.launcher.apps_scanned_at = Some(Instant::now());
                if matches!(self.state.mode, NotchMode::Launcher) {
                    self.refresh_launcher();
                }
            }
            AppEvent::AlbumArtLoaded {
                url,
                image,
                dominant,
            } => {
                if url == self.art_requested {
                    self.state.album_art = image.map(|image| AlbumArt {
                        url,
                        image,
                        dominant: dominant
                            .map(|c| tiny_skia::Color::from_rgba8(c[0], c[1], c[2], 255))
                            .unwrap_or(self.state.colors.accent),
                    });
                    self.state.sync_spring_targets();
                    self.request_redraw();
                }
            }
            AppEvent::ChameleonPalette {
                path,
                accent,
                surface,
                swatches,
            } => {
                if self.state.config.tools.chameleon {
                    info!(
                        "Chameleon palette from {path}: accent #{:02x}{:02x}{:02x} ({} swatches)",
                        accent[0],
                        accent[1],
                        accent[2],
                        swatches.len()
                    );
                    self.state.apply_chameleon(crate::state::ChameleonColors {
                        accent: tiny_skia::Color::from_rgba8(accent[0], accent[1], accent[2], 255),
                        surface: tiny_skia::Color::from_rgba8(
                            surface[0], surface[1], surface[2], 255,
                        ),
                    });
                    self.state.wiggle_phase = Some(0.0);
                    self.request_redraw();
                }
            }
            AppEvent::ClipboardText(text) => {
                if self.state.clipboard.last_self_set.as_deref() == Some(text.as_str()) {
                    return;
                }
                if self.state.clipboard.push(text) {
                    if matches!(self.state.mode, NotchMode::Launcher)
                        && self.state.launcher.tab == LauncherTab::Clipboard
                    {
                        self.refresh_launcher();
                    } else if matches!(self.state.mode, NotchMode::Idle) {
                        // "Noted!" — a tiny glance blink
                        self.state.trigger_blink(false);
                        self.request_redraw();
                    }
                }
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
                if matches!(target.as_str(), "follow" | "all") {
                    self.state.config.geometry.output = target.clone();
                    self.persist_config();
                    self.apply_output_mode();
                    self.request_redraw();
                    return serde_json::json!({"ok": true, "output": target}).to_string();
                }
                self.destroy_mirrors();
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
                self.schedule_dodge_return();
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
            ControlRequest::Launcher { tab, toggle, query } => {
                let tab = tab
                    .as_deref()
                    .and_then(LauncherTab::from_str_loose)
                    .unwrap_or(LauncherTab::Apps);
                if matches!(self.state.mode, NotchMode::Launcher) {
                    if toggle && self.state.launcher.tab == tab {
                        self.close_launcher();
                        return "{\"ok\":true,\"launcher\":\"closed\"}".into();
                    }
                    self.state.launcher.set_tab(tab);
                    self.refresh_launcher();
                } else {
                    if matches!(self.state.mode, NotchMode::ExpandedHub) {
                        self.leave_expanded_hub();
                    }
                    self.open_launcher(tab);
                }
                if let Some(q) = query {
                    self.state.launcher.clear_query();
                    self.state.launcher.push_text(&q);
                    self.refresh_launcher();
                }
                serde_json::json!({"ok": true, "launcher": tab.label()}).to_string()
            }
            ControlRequest::Caffeine { action } => {
                let (on, mins) = match action {
                    SwitchAction::Toggle => (self.state.caffeine.is_none(), None),
                    SwitchAction::On => (true, None),
                    SwitchAction::Off => (false, None),
                    SwitchAction::For(m) => (true, Some(m)),
                };
                match self.set_caffeine(on, mins) {
                    Ok(()) => serde_json::json!({
                        "ok": true,
                        "caffeine": self.state.caffeine.map(|c| c.label())
                    })
                    .to_string(),
                    Err(e) => {
                        self.synthetic_notification("Kafein açılamadı", &e);
                        serde_json::json!({"ok": false, "error": e}).to_string()
                    }
                }
            }
            ControlRequest::Timer { action } => {
                let pomo = self.state.config.tools.pomodoro_minutes.clamp(1, 240) * 60;
                let brk = self.state.config.tools.break_minutes.clamp(1, 120) * 60;
                match action {
                    TimerAction::Pomodoro => self.start_timer(TimerKind::Focus, pomo),
                    TimerAction::Break => self.start_timer(TimerKind::Break, brk),
                    TimerAction::Countdown(secs) => self.start_timer(TimerKind::Countdown, secs),
                    TimerAction::Stop => self.stop_timer(),
                    TimerAction::Toggle => {
                        if self.state.timer.is_some() {
                            self.stop_timer();
                        } else {
                            self.start_timer(TimerKind::Focus, pomo);
                        }
                    }
                }
                serde_json::json!({
                    "ok": true,
                    "timer": self.state.timer.as_ref().map(|t| t.label())
                })
                .to_string()
            }
            ControlRequest::Power { action } => {
                if matches!(self.state.mode, NotchMode::ExpandedHub) {
                    self.leave_expanded_hub();
                }
                if !matches!(self.state.mode, NotchMode::Launcher) {
                    self.open_launcher(LauncherTab::Power);
                } else {
                    self.state.launcher.set_tab(LauncherTab::Power);
                    self.refresh_launcher();
                }
                if let Some(p) = PowerAction::from_str_loose(&action) {
                    if let Some(idx) = PowerAction::ALL.iter().position(|q| *q == p) {
                        self.state.launcher.select(idx);
                        self.request_redraw();
                    }
                }
                serde_json::json!({"ok": true, "power_menu": true}).to_string()
            }
            ControlRequest::Clipboard { action } => match action {
                ClipboardAction::Show => {
                    let _ = self.handle_control_request(ControlRequest::Launcher {
                        tab: Some("clipboard".into()),
                        toggle: false,
                        query: None,
                    });
                    "{\"ok\":true}".into()
                }
                ClipboardAction::List => {
                    let items: Vec<serde_json::Value> = self
                        .state
                        .clipboard
                        .iter()
                        .map(|e| serde_json::json!({"preview": e.preview(), "pinned": e.pinned}))
                        .collect();
                    serde_json::json!({"ok": true, "entries": items}).to_string()
                }
                ClipboardAction::Clear => {
                    let n = self.state.clipboard.clear_unpinned();
                    if matches!(self.state.mode, NotchMode::Launcher) {
                        self.refresh_launcher();
                    }
                    serde_json::json!({"ok": true, "cleared": n}).to_string()
                }
            },
            ControlRequest::Chameleon { action } => {
                let next = match action {
                    SwitchAction::Toggle => !self.state.config.tools.chameleon,
                    SwitchAction::On | SwitchAction::For(_) => true,
                    SwitchAction::Off => false,
                };
                self.state.config.tools.chameleon = next;
                self.persist_config();
                if next {
                    self.request_chameleon_palette();
                } else {
                    self.state.chameleon = None;
                    self.state.clear_chameleon();
                }
                self.request_redraw();
                serde_json::json!({"ok": true, "chameleon": next}).to_string()
            }
            ControlRequest::Wallpaper { action, value } => {
                let v = value.unwrap_or_default();
                match action.as_str() {
                    "next" => self.wallpaper_step(1),
                    "prev" => self.wallpaper_step(-1),
                    "random" => self.wallpaper_step(0),
                    "mode" => {
                        self.state.config.wallpaper.mode =
                            crate::wallengine::Placement::parse(&v).as_str().into();
                        self.persist_config();
                        self.wall_invalidate();
                    }
                    "transition" => {
                        self.state.config.wallpaper.transition =
                            crate::wallengine::TransitionKind::parse(&v).as_str().into();
                        self.persist_config();
                    }
                    "slideshow" => {
                        self.state.config.wallpaper.slideshow_minutes =
                            v.trim_end_matches(['m', 'M']).trim().parse().unwrap_or(0);
                        self.persist_config();
                        self.wall_schedule_slideshow();
                    }
                    "engine" => {
                        self.state.config.wallpaper.engine = if v.eq_ignore_ascii_case("external") {
                            "external".into()
                        } else {
                            "builtin".into()
                        };
                        self.persist_config();
                        self.wall_invalidate();
                    }
                    _ => {
                        let path = crate::wallpaper::expand_tilde(&v);
                        if !path.is_file() {
                            return serde_json::json!({"ok": false, "error": format!("not a file: {}", path.display())}).to_string();
                        }
                        self.set_wallpaper(path);
                    }
                }
                self.request_redraw();
                let w = &self.state.config.wallpaper;
                serde_json::json!({
                    "ok": true,
                    "wallpaper": w.current,
                    "engine": w.engine,
                    "mode": w.mode,
                    "transition": w.transition,
                    "slideshow_minutes": w.slideshow_minutes,
                })
                .to_string()
            }
            ControlRequest::Reload => match load_from_path(&self.config_path) {
                Ok(cfg) => {
                    self.brightness.update_config(&cfg.brightness);
                    self.layer.set_exclusive_zone(cfg.geometry.exclusive_zone);
                    let wall_was = self.wall_signature();
                    self.state.apply_config(cfg);
                    if self.wall_signature() != wall_was {
                        self.wall_invalidate();
                    }
                    self.wall_schedule_slideshow();
                    self.apply_chameleon_colors();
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
                    NotchMode::Launcher => "launcher",
                    NotchMode::TrayMenu => "tray-menu",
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
                    "kbd_backlight": self.state.kbd_backlight.map(|k| serde_json::json!({"level": k.level, "max": k.max})),
                    "caffeine": self.state.caffeine.map(|c| c.label()),
                    "timer": self.state.timer.as_ref().map(|t| t.label()),
                    "clipboard_entries": self.state.clipboard.len(),
                    "clipboard_protocol": match self.data_control { Some(DataControlManager::Ext(_)) => "ext-data-control-v1", Some(DataControlManager::Wlr(_)) => "zwlr-data-control-v1", None => "none" },
                    "chameleon": self.state.config.tools.chameleon,
                    "wallpaper": self.state.config.wallpaper.current,
                    "wallpaper_engine": self.state.config.wallpaper.engine,
                    "wallpaper_surfaces": self.wall.surfaces.len(),
                    "launcher_apps": self.state.launcher.apps.len(),
                    "mirrors": self.mirrors.iter().map(|m| m.name.clone()).collect::<Vec<_>>()
                })
                .to_string()
            }
        }
    }

    /// Pointer input goes to the Slint Hub layer while the Hub is open.
    fn hub_routes_pointer(&self) -> bool {
        matches!(self.state.mode, NotchMode::ExpandedHub) && self.renderer.hub.is_some()
    }

    /// Execute what the user did in the Slint Hub. Returns `true` if anything ran.
    fn run_hub_commands(&mut self) -> bool {
        use crate::ui::HubCommand as C;
        let cmds = match self.renderer.hub.as_ref() {
            Some(h) => h.take_commands(),
            None => return false,
        };
        let any = !cmds.is_empty();
        for cmd in cmds {
            match cmd {
                C::Workspace(i) => {
                    if let Some(id) = self.state.workspaces.get(i).map(|w| w.id) {
                        self.activate_hit(Some(HitAction::Workspace(id)), 0.0, 0.0);
                    }
                }
                C::OpenPage(tab) => {
                    self.select_hub_tab(tab);
                    if tab == HubTab::Settings {
                        self.request_wallpaper_thumbs();
                    }
                }
                C::MediaPrev => self.activate_hit(Some(HitAction::MediaPrev), 0.0, 0.0),
                C::MediaToggle => self.activate_hit(Some(HitAction::MediaPlayPause), 0.0, 0.0),
                C::MediaNext => self.activate_hit(Some(HitAction::MediaNext), 0.0, 0.0),
                C::Seek { frac, commit } => {
                    self.state.seek_preview = Some(frac.clamp(0.0, 1.0));
                    if commit {
                        self.commit_seek();
                    }
                }
                C::ToggleWifi => self.activate_hit(Some(HitAction::WifiToggle), 0.0, 0.0),
                C::ToggleBt => self.activate_hit(Some(HitAction::BluetoothToggle), 0.0, 0.0),
                C::ToggleDnd => self.activate_hit(Some(HitAction::ToggleDnd), 0.0, 0.0),
                C::ToggleCaffeine => self.activate_hit(Some(HitAction::ToggleCaffeine), 0.0, 0.0),
                C::ToggleTimer => self.activate_hit(Some(HitAction::ToggleTimer), 0.0, 0.0),
                C::OpenClipboard => self.activate_hit(
                    Some(HitAction::OpenLauncherTab(
                        crate::launcher::LauncherTab::Clipboard,
                    )),
                    0.0,
                    0.0,
                ),
                C::OpenPower => self.activate_hit(
                    Some(HitAction::OpenLauncherTab(
                        crate::launcher::LauncherTab::Power,
                    )),
                    0.0,
                    0.0,
                ),
                C::ToggleMic => self.activate_hit(Some(HitAction::AudioMicMute), 0.0, 0.0),
                C::CycleSink => self.activate_hit(Some(HitAction::AudioCycleSink), 0.0, 0.0),
                C::TrayClick { index, right, x, y } => {
                    if right {
                        self.request_tray_menu(index, x, y);
                    } else {
                        self.activate_hit(Some(HitAction::TrayItem(index)), x, y);
                    }
                }
                C::SetVolume(v) => self.apply_slider_drag(DragTarget::Audio { x: 0.0, w: 1.0 }, v),
                C::ToggleMute => self.activate_hit(Some(HitAction::AudioMute), 0.0, 0.0),
                C::SetBrightness(v) => {
                    if self.state.internal_backlight.is_some() {
                        self.apply_slider_drag(
                            DragTarget::InternalBrightness { x: 0.0, w: 1.0 },
                            v.max(0.01),
                        );
                    } else if let Some(bus) = self.state.external_displays.first().map(|d| d.bus) {
                        self.apply_slider_drag(
                            DragTarget::ExternalBrightness {
                                bus,
                                x: 0.0,
                                w: 1.0,
                            },
                            v,
                        );
                    }
                }
                C::WifiRescan => self.activate_hit(Some(HitAction::WifiRescan), 0.0, 0.0),
                C::WifiConnect(i) => self.activate_hit(Some(HitAction::WifiConnect(i)), 0.0, 0.0),
                C::CalPrev => self.activate_hit(Some(HitAction::CalendarPrevMonth), 0.0, 0.0),
                C::CalNext => self.activate_hit(Some(HitAction::CalendarNextMonth), 0.0, 0.0),
                C::CalToday => self.activate_hit(Some(HitAction::CalendarToday), 0.0, 0.0),
                C::AlertDismiss(i) => {
                    self.activate_hit(Some(HitAction::HistoryDismiss(i)), 0.0, 0.0)
                }
                C::AlertsClear => self.activate_hit(Some(HitAction::HistoryClearAll), 0.0, 0.0),
                C::Theme(i) => self.activate_hit(Some(HitAction::ApplyThemePreset(i)), 0.0, 0.0),
                C::Swatch(i) => self.activate_hit(Some(HitAction::SelectAccentSwatch(i)), 0.0, 0.0),
                C::Hue(v) => {
                    self.apply_slider_drag(DragTarget::AccentHue { x: 0.0, w: 1.0 }, v);
                    self.persist_config_soon();
                }
                C::BgOpacity(v) => {
                    self.apply_slider_drag(DragTarget::BgOpacity { x: 0.0, w: 1.0 }, v);
                    self.persist_config_soon();
                }
                C::Anim(i) => {
                    if let Some(p) = crate::ui::host_anim_preset(i) {
                        self.activate_hit(Some(HitAction::SetAnimPreset(p)), 0.0, 0.0);
                    }
                }
                C::ToggleEyes => self.activate_hit(Some(HitAction::ToggleCompanion), 0.0, 0.0),
                C::Output(i) => {
                    let n = self.state.available_outputs.len();
                    if i == 0 {
                        self.activate_hit(Some(HitAction::SelectOutput(None)), 0.0, 0.0);
                    } else if i <= n {
                        self.activate_hit(Some(HitAction::SelectOutput(Some(i - 1))), 0.0, 0.0);
                    } else {
                        let output = if i == n + 1 { "follow" } else { "all" };
                        self.handle_control_request(ControlRequest::SetOutput {
                            output: output.into(),
                        });
                    }
                }
                C::WallSelect(i) => {
                    if let Some(p) = self.renderer.hub_inputs.thumbs.get(i).cloned() {
                        self.set_wallpaper(p);
                    }
                }
                C::WallBrowse => self.activate_hit(Some(HitAction::WallpaperBrowse), 0.0, 0.0),
                C::WallModeNext => self.activate_hit(Some(HitAction::WallpaperCycleMode), 0.0, 0.0),
                C::WallTransitionNext => {
                    self.activate_hit(Some(HitAction::WallpaperCycleTransition), 0.0, 0.0)
                }
                C::Slideshow(i) => {
                    let minutes = crate::ui::SLIDESHOW_STEPS.get(i).copied().unwrap_or(0);
                    self.state.config.wallpaper.slideshow_minutes = minutes;
                    self.persist_config();
                    self.wall_schedule_slideshow();
                }
                C::Display(i, v) => {
                    if let Some(bus) = self.state.external_displays.get(i).map(|d| d.bus) {
                        self.apply_slider_drag(
                            DragTarget::ExternalBrightness {
                                bus,
                                x: 0.0,
                                w: 1.0,
                            },
                            v,
                        );
                    }
                }
                C::Kbd(v) => self.apply_slider_drag(DragTarget::KbdBacklight { x: 0.0, w: 1.0 }, v),
            }
        }
        if any {
            self.request_redraw();
        }
        any
    }

    /// Apply a dragged / previewed media position.
    fn commit_seek(&mut self) {
        if let Some(frac) = self.state.seek_preview.take() {
            let len = self.state.media.length_us.max(0);
            let pos = (len as f64 * f64::from(frac)) as i64;
            self.dbus.media_set_position(
                self.state.media.track_id.clone(),
                pos,
                self.state.media.position_us,
            );
            self.state.media.position_us = pos;
            self.state.springs.media_progress.set_target(frac);
        }
    }

    /// Save the config shortly after the last slider change (not on every motion event).
    fn persist_config_soon(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.persist_timer);
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(700)),
            |_, _, app: &mut BarCrabApp| {
                app.persist_timer = None;
                app.persist_config();
                TimeoutAction::Drop
            },
        ) {
            self.persist_timer = Some(tok);
        }
    }

    /// Settings page: show up to 6 wallpapers around the current one and decode the
    /// thumbnails that are missing (small, in a worker thread).
    fn request_wallpaper_thumbs(&mut self) {
        if self.state.wallpapers.is_empty() {
            return;
        }
        let current = crate::wallpaper::expand_tilde(&self.state.config.wallpaper.current);
        let n = self.state.wallpapers.len();
        let at = self
            .state
            .wallpapers
            .iter()
            .position(|p| *p == current)
            .unwrap_or(0);
        let start = at.saturating_sub(2).min(n.saturating_sub(6));
        let list: Vec<PathBuf> = self
            .state
            .wallpapers
            .iter()
            .skip(start)
            .take(6)
            .cloned()
            .collect();
        self.renderer.hub_inputs.thumbs = list.clone();
        let missing: Vec<PathBuf> = list
            .into_iter()
            .filter(|p| self.renderer.hub.as_ref().is_some_and(|h| !h.has_thumb(p)))
            .collect();
        if missing.is_empty() {
            return;
        }
        let tx = self.event_tx.clone();
        let _ = std::thread::Builder::new()
            .name("barcrab-thumbs".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                for path in missing {
                    if let Ok(f) = crate::wallengine::decode::render_file(
                        &path,
                        176,
                        100,
                        crate::wallengine::Placement::Fill,
                        [11, 11, 13],
                    ) {
                        let _ = tx.send(AppEvent::WallpaperThumb {
                            path,
                            width: f.width,
                            height: f.height,
                            bgra: f.bgra,
                        });
                    }
                }
            });
        self.request_redraw();
    }

    /// Run the action behind a left click (shared by the tiny-skia hit regions and the
    /// Slint Hub callbacks).
    fn activate_hit(&mut self, hit: Option<HitAction>, px: f32, py: f32) {
        match hit {
            Some(HitAction::TrayMenuRow(idx)) => {
                self.activate_tray_menu_row(idx);
            }
            Some(HitAction::TrayMenuBack) => {
                if let Some(m) = self.state.tray_menu.as_mut() {
                    m.back();
                }
                self.state.sync_spring_targets();
                self.request_redraw();
            }
            Some(HitAction::Workspace(id)) => {
                self.compositor_backend.focus_workspace(id);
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
                    Self::cancel_timer(&self.loop_handle, &mut self.companion_question_timer);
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
                Self::cancel_timer(&self.loop_handle, &mut self.companion_question_timer);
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
                let menu_only = self
                    .state
                    .tray_items
                    .get(idx)
                    .is_some_and(|t| t.item_is_menu && !t.menu_path.is_empty());
                if menu_only {
                    self.request_tray_menu(idx, px, py);
                } else if let Some(item) = self.state.tray_items.get(idx).cloned() {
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
            Some(HitAction::WallpaperBrowse) => {
                self.wallpaper
                    .pick_file_dialog(self.state.wallpaper_dir.clone(), self.event_tx.clone());
            }
            Some(HitAction::WallpaperCycleMode) => {
                let next =
                    crate::wallengine::Placement::parse(&self.state.config.wallpaper.mode).next();
                self.state.config.wallpaper.mode = next.as_str().into();
                self.persist_config();
                self.wall_invalidate();
                self.request_redraw();
            }
            Some(HitAction::WallpaperCycleTransition) => {
                let next = crate::wallengine::TransitionKind::parse(
                    &self.state.config.wallpaper.transition,
                )
                .next();
                self.state.config.wallpaper.transition = next.as_str().into();
                self.persist_config();
                self.request_redraw();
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
            Some(HitAction::LauncherTab(tab)) => {
                self.state.launcher.set_tab(tab);
                self.refresh_launcher();
            }
            Some(HitAction::LauncherRow(i)) => {
                if self.state.launcher.selected == i {
                    self.activate_launcher(Some(i));
                } else {
                    self.state.launcher.select(i);
                    self.request_redraw();
                }
            }
            Some(HitAction::ToggleCaffeine) => {
                let on = self.state.caffeine.is_none();
                if let Err(e) = self.set_caffeine(on, None) {
                    self.synthetic_notification("Kafein açılamadı", &e);
                }
            }
            Some(HitAction::ToggleTimer) => {
                if self.state.timer.is_some() {
                    self.stop_timer();
                } else {
                    let m = self.state.config.tools.pomodoro_minutes.clamp(1, 240);
                    self.start_timer(TimerKind::Focus, m * 60);
                }
            }
            Some(HitAction::OpenLauncherTab(tab)) => {
                self.leave_expanded_hub();
                self.open_launcher(tab);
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
    // ------------------------------------------------------------------
    // Tray menus (DBusMenu)
    // ------------------------------------------------------------------

    /// Right-click (or click on a menu-only item): ask the app for its DBusMenu.
    /// Items without one fall back to `StatusNotifierItem.ContextMenu`.
    fn request_tray_menu(&mut self, idx: usize, px: f32, py: f32) {
        let Some(item) = self.state.tray_items.get(idx).cloned() else {
            return;
        };
        if item.menu_path.is_empty() {
            self.dbus.tray_action(
                item.bus_name,
                item.object_path,
                "ContextMenu",
                px.round() as i32,
                py.round() as i32,
            );
            return;
        }
        let same = self
            .state
            .tray_menu
            .as_ref()
            .is_some_and(|m| m.service == item.service);
        if matches!(self.state.mode, NotchMode::TrayMenu) {
            self.close_tray_menu();
            if same {
                return;
            }
        }
        self.pending_tray_menu = Some((item.service.clone(), px, py));
        self.dbus
            .tray_menu_open(item.service, item.bus_name, item.menu_path);
    }

    fn open_tray_menu(&mut self, service: String, root: crate::dbus::menu::MenuNode) {
        // A refreshed layout (after entering a submenu) for the menu already on screen.
        if matches!(self.state.mode, NotchMode::TrayMenu) {
            if let Some(m) = self.state.tray_menu.as_mut() {
                if m.service == service {
                    m.replace_root(root);
                    self.state.sync_spring_targets();
                    self.request_redraw();
                }
            }
            return;
        }
        let requested = self
            .pending_tray_menu
            .take()
            .is_some_and(|(pending, _, _)| pending == service);
        if !requested {
            return;
        }
        let Some(item) = self
            .state
            .tray_items
            .iter()
            .find(|t| t.service == service)
            .cloned()
        else {
            return;
        };
        if matches!(self.state.mode, NotchMode::Launcher) {
            self.close_launcher();
        }
        Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.hub_close_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.osd_timer);
        self.state.dismiss_companion_question();
        let title = [&item.title, &item.tooltip, &item.id]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_default();
        let mut menu = crate::traymenu::TrayMenuState::new(
            service,
            item.bus_name,
            item.menu_path,
            title,
            item.icon,
            root,
        );
        menu.move_selection(1);
        self.state.tray_menu = Some(menu);
        self.state.set_mode(NotchMode::TrayMenu);
        self.state.springs.height.impulse(180.0);
        self.state.springs.eye_curious.set_target(0.4);
        self.state.trigger_blink(false);
        self.state.springs.claw_y.snap(0.0);
        self.layer
            .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        self.layer.commit();
        self.request_redraw();
    }

    fn close_tray_menu(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.tray_menu_timer);
        if let Some(m) = self.state.tray_menu.take() {
            self.dbus
                .tray_menu_event(m.bus_name, m.menu_path, 0, "closed");
        }
        if !matches!(self.state.mode, NotchMode::TrayMenu) {
            return;
        }
        self.state.springs.eye_curious.set_target(0.0);
        self.layer
            .set_keyboard_interactivity(KeyboardInteractivity::None);
        self.layer.commit();
        if self.state.active_notification.is_some() {
            self.state.set_mode(NotchMode::Notification);
            self.schedule_notification_timer();
        } else {
            self.state.set_mode(NotchMode::Idle);
        }
        self.request_redraw();
    }

    /// Click / Enter on a row: enter a submenu, or send `clicked` and close.
    fn activate_tray_menu_row(&mut self, idx: usize) {
        let Some(m) = self.state.tray_menu.as_mut() else {
            return;
        };
        let Some(node) = m.rows().get(idx).map(|n| (*n).clone()) else {
            return;
        };
        if !node.is_activatable() {
            return;
        }
        m.hover(idx);
        if node.submenu {
            if m.enter(node.id) {
                self.dbus.tray_menu_submenu(
                    m.service.clone(),
                    m.bus_name.clone(),
                    m.menu_path.clone(),
                    node.id,
                );
            }
            self.state.springs.claw_snap.impulse(6.0);
            self.state.sync_spring_targets();
            self.request_redraw();
            return;
        }
        self.dbus
            .tray_menu_event(m.bus_name.clone(), m.menu_path.clone(), node.id, "clicked");
        self.close_tray_menu();
    }

    fn tray_menu_key(&mut self, event: KeyEvent) {
        let Some(m) = self.state.tray_menu.as_mut() else {
            return;
        };
        match event.keysym {
            Keysym::Escape => {
                if !m.back() {
                    self.close_tray_menu();
                    return;
                }
            }
            Keysym::Left | Keysym::KP_Left | Keysym::BackSpace => {
                m.back();
            }
            Keysym::Up | Keysym::KP_Up => m.move_selection(-1),
            Keysym::Down | Keysym::KP_Down | Keysym::Tab => m.move_selection(1),
            Keysym::ISO_Left_Tab => m.move_selection(-1),
            Keysym::Right | Keysym::KP_Right => {
                if let Some(i) = m
                    .selected
                    .filter(|_| m.selected_node().is_some_and(|n| n.submenu))
                {
                    self.activate_tray_menu_row(i);
                    return;
                }
            }
            Keysym::Return | Keysym::KP_Enter | Keysym::space => {
                if let Some(i) = m.selected {
                    self.activate_tray_menu_row(i);
                    return;
                }
            }
            _ => return,
        }
        self.state.sync_spring_targets();
        self.request_redraw();
    }

    // ------------------------------------------------------------------
    // Spotlight launcher
    // ------------------------------------------------------------------

    fn open_launcher(&mut self, tab: LauncherTab) {
        Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.hub_close_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.osd_timer);
        Self::cancel_timer(&self.loop_handle, &mut self.telemetry_timer);
        self.state.dismiss_companion_question();
        self.state.launcher.open(tab);
        if self.state.launcher.needs_scan() {
            self.state.launcher.apps_loading = true;
            let tx = self.event_tx.clone();
            let _ = std::thread::Builder::new()
                .name("barcrab-apps".into())
                .spawn(move || {
                    let apps = desktop::scan_applications();
                    let _ = tx.send(AppEvent::AppsScanned(apps));
                });
        }
        self.state.launcher.refresh(&self.state.clipboard);
        self.state.set_mode(NotchMode::Launcher);
        // The jaw drops with a little overshoot; eyes pop up surprised.
        self.state.springs.height.impulse(260.0);
        self.state.springs.eye_curious.set_target(0.6);
        self.state.trigger_blink(false);
        self.state.springs.claw_y.snap(0.0);
        self.layer
            .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        self.layer.commit();
        self.request_redraw();
    }

    fn close_launcher(&mut self) {
        if !matches!(self.state.mode, NotchMode::Launcher) {
            return;
        }
        self.state.launcher.close();
        self.renderer.app_icons.clear();
        self.state.springs.eye_curious.set_target(0.0);
        self.state.springs.eye_worried.set_target(0.0);
        Self::cancel_timer(&self.loop_handle, &mut self.power_timer);
        self.layer
            .set_keyboard_interactivity(KeyboardInteractivity::None);
        self.layer.commit();
        if self.state.active_notification.is_some() {
            self.state.set_mode(NotchMode::Notification);
            self.schedule_notification_timer();
        } else {
            self.state.set_mode(NotchMode::Idle);
        }
        self.request_redraw();
    }

    fn refresh_launcher(&mut self) {
        self.state.launcher.refresh(&self.state.clipboard);
        let worried = self.state.launcher.power_armed.is_some();
        self.state
            .springs
            .eye_worried
            .set_target(if worried { 1.0 } else { 0.0 });
        self.state.sync_spring_targets();
        self.request_redraw();
    }

    fn launcher_key(&mut self, event: KeyEvent) {
        if !matches!(self.state.mode, NotchMode::Launcher) {
            return;
        }
        let ks = event.keysym;
        let ctrl = self.modifiers.ctrl;
        let shift = self.modifiers.shift;
        let tab = self.state.launcher.tab;
        match ks {
            Keysym::Escape => {
                if self.state.launcher.power_armed.is_some() {
                    self.state.launcher.power_armed = None;
                    self.refresh_launcher();
                } else {
                    self.close_launcher();
                }
                return;
            }
            Keysym::Return | Keysym::KP_Enter => {
                self.activate_launcher(None);
                return;
            }
            Keysym::Up | Keysym::KP_Up => self.state.launcher.move_selection(-1),
            Keysym::Down | Keysym::KP_Down => self.state.launcher.move_selection(1),
            Keysym::Page_Up => self
                .state
                .launcher
                .move_selection(-(crate::launcher::MAX_ROWS as i32)),
            Keysym::Page_Down => self
                .state
                .launcher
                .move_selection(crate::launcher::MAX_ROWS as i32),
            Keysym::Tab => self.state.launcher.cycle_tab(if shift { -1 } else { 1 }),
            Keysym::ISO_Left_Tab => self.state.launcher.cycle_tab(-1),
            Keysym::BackSpace => {
                if ctrl {
                    self.state.launcher.delete_word();
                } else if !self.state.launcher.backspace() && tab != LauncherTab::Apps {
                    self.state.launcher.set_tab(LauncherTab::Apps);
                }
            }
            Keysym::Delete if tab == LauncherTab::Clipboard => {
                if let Some(LauncherAction::Clip(i)) = self.state.launcher.selected_action() {
                    self.state.clipboard.remove(i);
                }
            }
            _ if ctrl => match ks {
                Keysym::u | Keysym::U => self.state.launcher.clear_query(),
                Keysym::w | Keysym::W => self.state.launcher.delete_word(),
                Keysym::j | Keysym::J | Keysym::n | Keysym::N => {
                    self.state.launcher.move_selection(1)
                }
                Keysym::k | Keysym::K => self.state.launcher.move_selection(-1),
                Keysym::p | Keysym::P if tab == LauncherTab::Clipboard => {
                    if let Some(LauncherAction::Clip(i)) = self.state.launcher.selected_action() {
                        self.state.clipboard.toggle_pin(i);
                    }
                }
                Keysym::p | Keysym::P => self.state.launcher.move_selection(-1),
                _ => return,
            },
            _ => {
                let Some(text) = event.utf8.as_deref() else {
                    return;
                };
                if text.chars().all(char::is_control) {
                    return;
                }
                self.state.launcher.push_text(text);
            }
        }
        self.refresh_launcher();
    }

    fn activate_launcher(&mut self, row: Option<usize>) {
        if let Some(i) = row {
            self.state.launcher.select(i);
        }
        let Some(action) = self.state.launcher.selected_action() else {
            self.state.springs.claw_snap.impulse(9.0);
            self.request_redraw();
            return;
        };
        match action {
            LauncherAction::App { idx, action } => {
                let Some(entry) = self.state.launcher.apps.get(idx).cloned() else {
                    return;
                };
                match desktop::launch(&entry, action) {
                    Ok(()) => {
                        self.state.launcher.bump_usage(&entry.id);
                        self.close_launcher();
                        self.celebrate(false);
                    }
                    Err(err) => {
                        warn!("Launching {} failed: {err}", entry.id);
                        self.state.launcher.status = Some("açılamadı".into());
                        self.state.springs.claw_snap.impulse(12.0);
                        self.flash_mood_worried(1400);
                        self.request_redraw();
                    }
                }
            }
            LauncherAction::CopyCalc(value) => {
                let expr = self
                    .state
                    .launcher
                    .query
                    .trim_start_matches('=')
                    .trim()
                    .to_string();
                self.state.launcher.push_calc_history(&expr, &value);
                self.set_clipboard_text(value);
                self.close_launcher();
                self.state.trigger_blink(true);
            }
            LauncherAction::Command(cmd) => {
                self.close_launcher();
                self.run_launcher_command(cmd);
            }
            LauncherAction::Power(p) => match self.state.launcher.press_power(p) {
                Some(p) => {
                    self.close_launcher();
                    self.execute_power(p);
                }
                None => {
                    // Armed: the crab gets nervous until confirmed or the window expires.
                    self.state.springs.eye_worried.set_target(1.0);
                    Self::cancel_timer(&self.loop_handle, &mut self.power_timer);
                    if let Ok(tok) = self.loop_handle.insert_source(
                        Timer::from_duration(Duration::from_millis(100)),
                        |_, _, app: &mut BarCrabApp| {
                            if app.state.launcher.power_armed_progress().is_some()
                                && matches!(app.state.mode, NotchMode::Launcher)
                            {
                                app.request_redraw();
                                return TimeoutAction::ToDuration(Duration::from_millis(100));
                            }
                            app.power_timer = None;
                            app.state.launcher.power_armed = None;
                            app.state.springs.eye_worried.set_target(0.0);
                            app.request_redraw();
                            TimeoutAction::Drop
                        },
                    ) {
                        self.power_timer = Some(tok);
                    }
                    self.refresh_launcher();
                }
            },
            LauncherAction::Clip(i) => {
                if let Some(text) = self.state.clipboard.promote(i) {
                    self.set_clipboard_text(text);
                }
                self.close_launcher();
                self.state.trigger_blink(false);
            }
        }
        self.request_redraw();
    }

    fn run_launcher_command(&mut self, cmd: CommandId) {
        let req = match cmd {
            CommandId::Caffeine => ControlRequest::Caffeine {
                action: SwitchAction::Toggle,
            },
            CommandId::Pomodoro => ControlRequest::Timer {
                action: TimerAction::Pomodoro,
            },
            CommandId::Timer5 => ControlRequest::Timer {
                action: TimerAction::Countdown(300),
            },
            CommandId::TimerStop => ControlRequest::Timer {
                action: TimerAction::Stop,
            },
            CommandId::Dnd => ControlRequest::Dnd {
                action: DndAction::Toggle,
            },
            CommandId::Dodge => ControlRequest::Dodge {
                action: DodgeAction::Toggle,
            },
            CommandId::OpenHub => ControlRequest::ToggleHub,
            CommandId::OpenSettings => ControlRequest::OpenSettings,
            CommandId::FollowOutput => {
                let next = if self.state.config.geometry.output.trim() == "follow" {
                    String::new()
                } else {
                    "follow".to_string()
                };
                ControlRequest::SetOutput { output: next }
            }
            CommandId::Chameleon => ControlRequest::Chameleon {
                action: SwitchAction::Toggle,
            },
            CommandId::ClearNotifications => ControlRequest::ClearNotifications,
            CommandId::ClearClipboard => ControlRequest::Clipboard {
                action: ClipboardAction::Clear,
            },
            CommandId::Reload => ControlRequest::Reload,
            CommandId::Poke => ControlRequest::PokeCompanion,
        };
        let _ = self.handle_control_request(req);
    }

    fn execute_power(&mut self, p: PowerAction) {
        match p {
            PowerAction::Lock => {
                let exe = std::env::current_exe()
                    .map(|e| e.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "barcrab".into());
                if let Err(e) = desktop::spawn_detached(&[exe, "lock".into()], None) {
                    warn!("Failed to start lockscreen: {e}");
                }
            }
            PowerAction::Suspend => self.dbus.login1_power("Suspend"),
            PowerAction::Reboot => self.dbus.login1_power("Reboot"),
            PowerAction::Shutdown => self.dbus.login1_power("PowerOff"),
            PowerAction::Logout => {
                let argv: Vec<String> = if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
                {
                    vec!["hyprctl".into(), "dispatch".into(), "exit".into()]
                } else if std::env::var_os("NIRI_SOCKET").is_some() {
                    vec![
                        "niri".into(),
                        "msg".into(),
                        "action".into(),
                        "quit".into(),
                        "--skip-confirmation".into(),
                    ]
                } else if std::env::var_os("SWAYSOCK").is_some() {
                    vec!["swaymsg".into(), "exit".into()]
                } else if let Ok(id) = std::env::var("XDG_SESSION_ID") {
                    vec!["loginctl".into(), "terminate-session".into(), id]
                } else {
                    vec![
                        "loginctl".into(),
                        "terminate-user".into(),
                        std::env::var("USER").unwrap_or_default(),
                    ]
                };
                if let Err(e) = desktop::spawn_detached(&argv, None) {
                    warn!("Logout failed: {e}");
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Crab moods
    // ------------------------------------------------------------------

    /// Happy crescent eyes + stalk wiggle (timer done, app launched, …).
    fn celebrate(&mut self, big: bool) {
        if !self.state.config.companion.enabled {
            return;
        }
        self.state.springs.eye_happy.set_target(1.0);
        self.state.wiggle_phase = Some(0.0);
        let ms = if big { 2400 } else { 700 };
        Self::cancel_timer(&self.loop_handle, &mut self.mood_timer);
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(ms)),
            |_, _, app: &mut BarCrabApp| {
                app.mood_timer = None;
                app.state.springs.eye_happy.set_target(0.0);
                app.request_redraw();
                TimeoutAction::Drop
            },
        ) {
            self.mood_timer = Some(tok);
        }
        self.request_redraw();
    }

    fn flash_mood_worried(&mut self, ms: u64) {
        self.state.springs.eye_worried.set_target(1.0);
        Self::cancel_timer(&self.loop_handle, &mut self.mood_timer);
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(ms)),
            |_, _, app: &mut BarCrabApp| {
                app.mood_timer = None;
                if app.state.launcher.power_armed.is_none() {
                    app.state.springs.eye_worried.set_target(0.0);
                }
                app.request_redraw();
                TimeoutAction::Drop
            },
        ) {
            self.mood_timer = Some(tok);
        }
    }

    /// Show a BarCrab-originated notification card (timer done, caffeine unsupported, …).
    fn synthetic_notification(&mut self, summary: &str, body: &str) {
        self.synthetic_notif_id = self.synthetic_notif_id.wrapping_add(1).max(0xB0C0_0000);
        let item = crate::event::NotificationItem {
            id: self.synthetic_notif_id,
            app_name: "BarCrab".into(),
            summary: summary.into(),
            body: body.into(),
            urgency: crate::event::NotificationUrgency::Normal,
            timeout_ms: Some(6500),
            has_default_action: false,
        };
        if self.state.push_notification(item) && matches!(self.state.mode, NotchMode::Notification)
        {
            self.schedule_notification_timer();
        }
        self.request_redraw();
    }

    // ------------------------------------------------------------------
    // Caffeine (zwp_idle_inhibit_manager_v1)
    // ------------------------------------------------------------------

    fn set_caffeine(&mut self, on: bool, minutes: Option<u32>) -> Result<(), String> {
        Self::cancel_timer(&self.loop_handle, &mut self.caffeine_timer);
        if let Some(inh) = self.idle_inhibitor.take() {
            inh.destroy();
        }
        if !on {
            self.state.caffeine = None;
            self.state.springs.eye_alert.set_target(0.0);
            self.state.sync_spring_targets();
            self.request_redraw();
            return Ok(());
        }
        let Some(mgr) = self.idle_inhibit_mgr.clone() else {
            self.state.caffeine = None;
            return Err("compositor zwp_idle_inhibit_manager_v1 desteklemiyor".into());
        };
        self.idle_inhibitor = Some(mgr.create_inhibitor(self.layer.wl_surface(), &self.qh, ()));
        let mins = minutes.or(Some(self.state.config.tools.caffeine_minutes).filter(|m| *m > 0));
        let until =
            mins.map(|m| Instant::now() + Duration::from_secs(u64::from(m.min(24 * 60)) * 60));
        self.state.caffeine = Some(CaffeineState {
            since: Instant::now(),
            until,
        });
        self.state.springs.eye_alert.set_target(1.0);
        self.state.trigger_blink(true);
        // Refresh the pill label each 30 s; turn off automatically when time is up.
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_secs(30)),
            |_, _, app: &mut BarCrabApp| {
                let expired = app
                    .state
                    .caffeine
                    .and_then(|c| c.until)
                    .is_some_and(|t| Instant::now() >= t);
                if expired {
                    app.caffeine_timer = None;
                    let _ = app.set_caffeine(false, None);
                    app.synthetic_notification("Kafein bitti", "Ekran yeniden uyuyabilir.");
                    return TimeoutAction::Drop;
                }
                if app.state.caffeine.is_none() {
                    app.caffeine_timer = None;
                    return TimeoutAction::Drop;
                }
                app.request_redraw();
                TimeoutAction::ToDuration(Duration::from_secs(30))
            },
        ) {
            self.caffeine_timer = Some(tok);
        }
        self.state.sync_spring_targets();
        self.request_redraw();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Pomodoro / countdown
    // ------------------------------------------------------------------

    fn start_timer(&mut self, kind: TimerKind, secs: u32) {
        Self::cancel_timer(&self.loop_handle, &mut self.timer_tick);
        self.state.timer = Some(TimerState {
            kind,
            started: Instant::now(),
            total: Duration::from_secs(u64::from(secs.clamp(1, 24 * 3600))),
        });
        self.state.trigger_blink(false);
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(1000)),
            |_, _, app: &mut BarCrabApp| {
                let Some(t) = app.state.timer.clone() else {
                    app.timer_tick = None;
                    return TimeoutAction::Drop;
                };
                if t.remaining().is_zero() {
                    app.timer_tick = None;
                    app.finish_timer(t.kind);
                    return TimeoutAction::Drop;
                }
                if matches!(app.state.mode, NotchMode::Idle | NotchMode::ExpandedHub) {
                    app.request_redraw();
                }
                // Wake exactly on the next whole second
                let ms = t.remaining().subsec_millis();
                TimeoutAction::ToDuration(Duration::from_millis(u64::from(if ms == 0 {
                    1000
                } else {
                    ms + 5
                })))
            },
        ) {
            self.timer_tick = Some(tok);
        }
        self.state.sync_spring_targets();
        self.request_redraw();
    }

    fn stop_timer(&mut self) {
        Self::cancel_timer(&self.loop_handle, &mut self.timer_tick);
        self.state.timer = None;
        self.state.sync_spring_targets();
        self.request_redraw();
    }

    fn finish_timer(&mut self, kind: TimerKind) {
        self.state.timer = None;
        self.celebrate(true);
        match kind {
            TimerKind::Focus => {
                let brk = self.state.config.tools.break_minutes.clamp(1, 120);
                let focus = self.state.config.tools.pomodoro_minutes;
                self.synthetic_notification(
                    "Mola zamanı",
                    &format!("{focus} dk odak bitti · {brk} dk mola başladı, biraz yürü."),
                );
                self.start_timer(TimerKind::Break, brk * 60);
            }
            TimerKind::Break => {
                self.synthetic_notification("Mola bitti", "Hadi bakalım, yeni bir tur?");
            }
            TimerKind::Countdown => {
                self.synthetic_notification("Süre doldu", "Geri sayım tamamlandı.");
            }
        }
        self.state.sync_spring_targets();
        self.request_redraw();
    }

    // ------------------------------------------------------------------
    // Clipboard (ext/wlr data-control)
    // ------------------------------------------------------------------

    fn ensure_data_device(&mut self) {
        if self.data_device.is_some() {
            return;
        }
        if let (Some(mgr), Some(seat)) = (self.data_control.as_ref(), self.seat.as_ref()) {
            self.data_device = Some(mgr.get_device(seat, &self.qh));
        }
    }

    /// Put `text` on the Wayland clipboard (we become the selection source).
    fn set_clipboard_text(&mut self, text: String) {
        self.state.clipboard.push(text.clone());
        self.state.clipboard.last_self_set = Some(text.clone());
        if let (Some(mgr), Some(dev)) = (self.data_control.as_ref(), self.data_device.as_ref()) {
            let src = mgr.create_source(&self.qh, std::sync::Arc::new(text));
            dev.set_selection(&src);
            if let Some(old) = self.clip_source.replace(src) {
                old.destroy();
            }
            return;
        }
        // Fallback when data-control is unavailable: `wl-copy` (wl-clipboard) if installed.
        let _ = std::thread::Builder::new()
            .name("barcrab-wlcopy".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                use std::io::Write;
                if let Ok(mut child) = std::process::Command::new("wl-copy")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                }
            });
    }

    // ------------------------------------------------------------------
    // Album art + Chameleon (worker threads, decoded off the UI thread)
    // ------------------------------------------------------------------

    fn request_album_art(&mut self, url: &str) {
        if !self.state.config.tools.album_art || url == self.art_requested {
            return;
        }
        self.art_requested = url.to_string();
        if url.is_empty() {
            self.state.album_art = None;
            return;
        }
        let url = url.to_string();
        let tx = self.event_tx.clone();
        let _ = std::thread::Builder::new()
            .name("barcrab-art".into())
            .spawn(move || {
                let bytes = fetch_url_bytes(&url);
                let decoded = bytes
                    .as_deref()
                    .and_then(|b| crate::imaging::decode(b, 256))
                    .and_then(|img| crate::imaging::square_cover(&img, 64));
                let dominant = decoded.as_ref().and_then(crate::imaging::dominant_color);
                let _ = tx.send(AppEvent::AlbumArtLoaded {
                    url,
                    image: decoded,
                    dominant,
                });
            });
    }

    fn request_chameleon_palette(&mut self) {
        let configured = shellexpand_home(self.state.config.wallpaper.current.trim());
        let tx = self.event_tx.clone();
        let _ = std::thread::Builder::new()
            .name("barcrab-chameleon".into())
            .spawn(move || {
                let path = if configured.is_empty() {
                    query_swww_wallpaper().unwrap_or_default()
                } else {
                    configured
                };
                if path.is_empty() {
                    return;
                }
                let Ok(meta) = std::fs::metadata(&path) else {
                    return;
                };
                if meta.len() as usize > crate::imaging::MAX_INPUT_BYTES {
                    return;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    return;
                };
                let Some(img) = crate::imaging::decode(&bytes, 160) else {
                    return;
                };
                drop(bytes);
                if let Some((accent, surface, swatches)) = crate::imaging::chameleon_palette(&img) {
                    let _ = tx.send(AppEvent::ChameleonPalette {
                        path,
                        accent,
                        surface,
                        swatches,
                    });
                }
            });
    }

    // ------------------------------------------------------------------
    // Multi-monitor: `output = "follow"` and `output = "all"` mirrors
    // ------------------------------------------------------------------

    fn output_mode(&self) -> &str {
        self.state.config.geometry.output.trim()
    }

    fn apply_output_mode(&mut self) {
        let mode = self.output_mode().to_string();
        match mode.as_str() {
            "follow" => {
                self.destroy_mirrors();
                let focused = self.state.focused_output.clone();
                if !focused.is_empty() && focused != self.bound_output {
                    self.rebind_output(&focused);
                }
            }
            "all" => {
                if self.bound_output.is_empty() {
                    if let Some(first) =
                        self.state.available_outputs.first().map(|o| o.name.clone())
                    {
                        self.rebind_output(&first);
                    }
                }
                self.rebuild_mirrors();
            }
            _ => self.destroy_mirrors(),
        }
    }

    fn destroy_mirrors(&mut self) {
        self.mirrors.clear();
    }

    fn rebuild_mirrors(&mut self) {
        self.mirrors.clear();
        if self.output_mode() != "all" {
            return;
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
        let outputs: Vec<(wl_output::WlOutput, String, u32)> = self
            .output_state
            .outputs()
            .filter_map(|o| {
                let info = self.output_state.info(&o)?;
                let name = info.name.clone()?;
                let w = info
                    .logical_size
                    .map(|(w, _)| w.max(320) as u32)
                    .unwrap_or(1920);
                Some((o, name, w))
            })
            .collect();
        for (out, name, width) in outputs {
            if name == self.bound_output {
                continue;
            }
            let surface = self.compositor_state.create_surface(&self.qh);
            let layer = self.layer_shell.create_layer_surface(
                &self.qh,
                surface,
                layer_kind,
                Some("barcrab-mirror"),
                Some(&out),
            );
            layer.set_anchor(Anchor::TOP | Anchor::LEFT);
            layer.set_size(self.state.canvas_width, self.state.canvas_height);
            layer.set_exclusive_zone(self.state.config.geometry.exclusive_zone);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            if let Ok(region) = Region::new(&self.compositor_state) {
                layer
                    .wl_surface()
                    .set_input_region(Some(region.wl_region()));
            }
            layer.commit();
            self.mirrors.push(MirrorSurface {
                layer,
                name,
                width,
                configured: false,
                last_margin: -1,
                last_input: Vec::new(),
                pool: None,
                buffer: None,
                dirty: true,
            });
        }
        info!(
            "Mirroring the notch on {} extra monitor(s)",
            self.mirrors.len()
        );
    }

    /// Left margin for a mirror on an output `out_w` wide, matching the primary's dock.
    fn mirror_margin(&self, out_w: u32) -> i32 {
        let canvas = self.state.canvas_width as f32;
        let prim_w = self.state.output_width;
        let prim_margin = self.state.surface_left_margin() as f32;
        let max_m = (out_w as f32 - canvas).max(0.0);
        let m = match self.state.dock_pos {
            crate::state::BarHorizontalPos::Center => {
                (out_w as f32 - canvas) * 0.5 + (prim_margin - (prim_w - canvas) * 0.5)
            }
            crate::state::BarHorizontalPos::Left => prim_margin,
            crate::state::BarHorizontalPos::Right => {
                out_w as f32 - canvas - ((prim_w - canvas) - prim_margin)
            }
        };
        m.clamp(0.0, max_m).round() as i32
    }

    fn draw_mirrors(&mut self, buf_w: i32, buf_h: i32, scale: i32) {
        if self.mirrors.is_empty() {
            return;
        }
        let rects = self.current_input_rects();
        let margins: Vec<i32> = self
            .mirrors
            .iter()
            .map(|m| self.mirror_margin(m.width))
            .collect();
        let stride = buf_w * 4;
        for (mirror, margin) in self.mirrors.iter_mut().zip(margins) {
            if !mirror.configured {
                continue;
            }
            mirror.dirty = true;
            // (Re)create the mirror's single buffer when the size changes
            if mirror
                .buffer
                .as_ref()
                .is_none_or(|(_, w, h)| *w != buf_w || *h != buf_h)
            {
                mirror.buffer = None;
                mirror.pool = SlotPool::new((stride * buf_h) as usize, &self.shm).ok();
                if let Some(pool) = mirror.pool.as_mut() {
                    if let Ok((b, _)) =
                        pool.create_buffer(buf_w, buf_h, stride, wl_shm::Format::Argb8888)
                    {
                        mirror.buffer = Some((b, buf_w, buf_h));
                    }
                }
            }
            let (Some(pool), Some((buffer, _, _))) = (mirror.pool.as_mut(), mirror.buffer.as_mut())
            else {
                continue;
            };
            // Still held by the compositor: skip; the next animation frame catches up.
            let Some(canvas) = buffer.canvas(pool) else {
                continue;
            };
            self.renderer
                .blit_to_argb8888(canvas, IntRect::new(0, 0, buf_w, buf_h));
            if margin != mirror.last_margin {
                mirror.layer.set_margin(0, 0, 0, margin);
                mirror.last_margin = margin;
            }
            if mirror.last_input != rects {
                if let Ok(region) = Region::new(&self.compositor_state) {
                    for r in &rects {
                        region.add(r.x, r.y, r.width, r.height);
                    }
                    mirror
                        .layer
                        .wl_surface()
                        .set_input_region(Some(region.wl_region()));
                    mirror.last_input = rects.clone();
                }
            }
            let surf = mirror.layer.wl_surface();
            surf.set_buffer_scale(scale);
            surf.damage_buffer(0, 0, buf_w, buf_h);
            if buffer.attach_to(surf).is_ok() {
                mirror.layer.commit();
                mirror.dirty = false;
            }
        }
    }

    /// Is `surface` one of ours (primary or a mirror)?
    fn owns_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        surface == self.layer.wl_surface()
            || self.mirrors.iter().any(|m| m.layer.wl_surface() == surface)
    }

    fn apply_chameleon_colors(&mut self) {
        let Some(ch) = self.state.chameleon else {
            return;
        };
        if !self.state.config.tools.chameleon {
            return;
        }
        self.state.apply_chameleon(ch);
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
            DragTarget::MediaSeek { x, w } => {
                self.state.seek_preview = Some(((px - x) / w.max(1.0)).clamp(0.0, 1.0));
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
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if surface != self.layer.wl_surface() {
            return;
        }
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
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if surface != self.layer.wl_surface() {
            return;
        }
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
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        // Mirrors (`output = "all"`) live on other monitors; only the primary sets the width.
        if surface == self.layer.wl_surface() {
            self.sync_active_output_width(Some(output));
        }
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
        self.wall_sync_surfaces();
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.refresh_available_outputs();
        self.maybe_rebind_target_output();
        self.wall_sync_surfaces();
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.refresh_available_outputs();
        self.wall_sync_surfaces();
    }
}

impl LayerShellHandler for BarCrabApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.wall_closed(layer) {
            return;
        }
        if let Some(pos) = self
            .mirrors
            .iter()
            .position(|m| m.layer.wl_surface() == layer.wl_surface())
        {
            self.mirrors.remove(pos);
            return;
        }
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if self.wall_configure(layer, configure.new_size) {
            return;
        }
        if let Some(m) = self
            .mirrors
            .iter_mut()
            .find(|m| m.layer.wl_surface() == layer.wl_surface())
        {
            m.configured = true;
            m.last_margin = -1;
            m.last_input.clear();
            self.request_redraw();
            return;
        }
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

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.seat.is_none() {
            self.seat = Some(seat);
            self.ensure_data_device();
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if self.seat.is_none() {
            self.seat = Some(seat.clone());
            self.ensure_data_device();
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            if let Ok(pointer) = self.seat_state.get_pointer(qh, &seat) {
                self.pointer = Some(pointer);
            }
        }
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            match self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(|app: &mut BarCrabApp, _kbd, event| {
                    app.launcher_key(event);
                }),
            ) {
                Ok(kbd) => self.keyboard = Some(kbd),
                Err(err) => warn!("Keyboard unavailable for Spotlight: {err}"),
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
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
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
            if !self.owns_surface(&event.surface) {
                continue;
            }
            let (px, py) = (event.position.0 as f32, event.position.1 as f32);
            self.state.pointer_pos = (px, py);

            match event.kind {
                PointerEventKind::Enter { .. } => {
                    if self.hub_routes_pointer() {
                        if let Some(hub) = self.renderer.hub.as_ref() {
                            hub.pointer_moved(px, py);
                        }
                    }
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
                    if let Some(hub) = self.renderer.hub.as_ref() {
                        hub.pointer_left();
                    }
                    self.state.pointer_inside = false;
                    self.state.hovered_action = None;
                    Self::cancel_timer(&self.loop_handle, &mut self.hover_open_timer);
                    if matches!(self.state.mode, NotchMode::TrayMenu) {
                        Self::cancel_timer(&self.loop_handle, &mut self.tray_menu_timer);
                        if let Ok(tok) = self.loop_handle.insert_source(
                            Timer::from_duration(Duration::from_millis(1100)),
                            |_, _, app: &mut BarCrabApp| {
                                app.tray_menu_timer = None;
                                if !app.state.pointer_inside {
                                    app.close_tray_menu();
                                }
                                TimeoutAction::Drop
                            },
                        ) {
                            self.tray_menu_timer = Some(tok);
                        }
                    }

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
                    if let Some(DragTarget::MediaSeek { x, w }) = self.state.drag_target {
                        let frac = ((px - x) / w.max(1.0)).clamp(0.0, 1.0);
                        self.state.seek_preview = Some(frac);
                        self.request_redraw();
                        continue;
                    }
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
                    if self.hub_routes_pointer() {
                        if let Some(hub) = self.renderer.hub.as_ref() {
                            hub.pointer_moved(px, py);
                        }
                        self.run_hub_commands();
                        self.request_redraw();
                        continue;
                    }
                    if let Some(drag) = self.state.drag_target {
                        self.apply_slider_drag(drag, px);
                    } else {
                        let new_hov = self.state.hit_test(px, py);
                        if new_hov != self.state.hovered_action {
                            self.state.hovered_action = new_hov;
                            if let (Some(HitAction::TrayMenuRow(i)), Some(m)) =
                                (new_hov, self.state.tray_menu.as_mut())
                            {
                                m.hover(i);
                            }
                            self.request_redraw();
                        }
                    }
                }
                PointerEventKind::Press { button, .. } => {
                    let hit = self.state.hit_test(px, py);
                    if self.hub_routes_pointer()
                        && hit != Some(HitAction::PokeCompanion)
                        && (button == BTN_LEFT || button == BTN_RIGHT)
                    {
                        if let Some(hub) = self.renderer.hub.as_ref() {
                            hub.pointer_button(px, py, button == BTN_RIGHT, true);
                        }
                        let handled = self.run_hub_commands();
                        self.request_redraw();
                        if handled || button == BTN_LEFT {
                            continue;
                        }
                    }
                    if button == BTN_RIGHT && matches!(self.state.mode, NotchMode::Launcher) {
                        self.close_launcher();
                        continue;
                    }
                    if button == BTN_RIGHT && matches!(self.state.mode, NotchMode::TrayMenu) {
                        self.close_tray_menu();
                        continue;
                    }
                    if button == BTN_RIGHT {
                        if let Some(HitAction::TrayItem(idx)) = hit {
                            self.request_tray_menu(idx, px, py);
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
                            self.schedule_dodge_return();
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

                    self.activate_hit(hit, px, py);
                }
                PointerEventKind::Release { button, .. } => {
                    if self.hub_routes_pointer() {
                        if let Some(hub) = self.renderer.hub.as_ref() {
                            hub.pointer_button(px, py, button == BTN_RIGHT, false);
                        }
                        self.run_hub_commands();
                        self.request_redraw();
                        continue;
                    }
                    if let Some(DragTarget::MediaSeek { .. }) = self.state.drag_target {
                        self.state.drag_target = None;
                        if let Some(frac) = self.state.seek_preview.take() {
                            let len = self.state.media.length_us.max(0);
                            let pos = (len as f64 * f64::from(frac)) as i64;
                            self.dbus.media_set_position(
                                self.state.media.track_id.clone(),
                                pos,
                                self.state.media.position_us,
                            );
                            self.state.media.position_us = pos;
                            self.state.springs.media_progress.set_target(frac);
                        }
                        self.request_redraw();
                        continue;
                    }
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
                    if self.hub_routes_pointer() {
                        let steps = if vertical.value120 != 0 {
                            vertical.value120 as f32 / 120.0
                        } else if vertical.discrete != 0 {
                            vertical.discrete as f32
                        } else {
                            (vertical.absolute / 10.0) as f32
                        };
                        if steps.abs() > 0.01 {
                            if let Some(hub) = self.renderer.hub.as_ref() {
                                hub.pointer_scroll(px, py, -steps * 40.0);
                            }
                            self.run_hub_commands();
                            self.request_redraw();
                        }
                        continue;
                    }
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
                    if matches!(self.state.mode, NotchMode::TrayMenu) {
                        if let Some(m) = self.state.tray_menu.as_mut() {
                            m.scroll_by(-delta_dir);
                        }
                        self.state.sync_spring_targets();
                        self.request_redraw();
                        continue;
                    }

                    // Wheel over the compact notch adjusts the volume (Hub pills handle their own).
                    let step = self.state.config.modules.audio_step.max(1);
                    let next =
                        (self.state.audio_volume as i32 + delta_dir * step).clamp(0, 150) as u8;
                    self.apply_volume(next, true);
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

// ----------------------------------------------------------------------
// Helpers for worker threads
// ----------------------------------------------------------------------

/// Read album art bytes: `file://` paths directly, `http(s)://` via `curl` (if installed).
/// TLS is deliberately not reimplemented; size and time are capped.
fn fetch_url_bytes(url: &str) -> Option<Vec<u8>> {
    let max = crate::imaging::MAX_INPUT_BYTES as u64;
    if let Some(path) = url.strip_prefix("file://") {
        let path = percent_decode(path);
        let meta = std::fs::metadata(&path).ok()?;
        if meta.len() > max {
            return None;
        }
        return std::fs::read(path).ok();
    }
    if url.starts_with('/') {
        return std::fs::read(url).ok();
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let out = std::process::Command::new("curl")
            .args([
                "-sfL",
                "--max-time",
                "6",
                "--max-filesize",
                &max.to_string(),
                "--proto",
                "=http,https",
                url,
            ])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if out.status.success() && !out.stdout.is_empty() {
            return Some(out.stdout);
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn shellexpand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    p.to_string()
}

/// Best-effort current wallpaper path from `swww query` / `awww query`.
fn query_swww_wallpaper() -> Option<String> {
    for bin in ["swww", "awww"] {
        let Ok(out) = std::process::Command::new(bin)
            .arg("query")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(idx) = line.find("image: ") {
                let path = line[idx + 7..].trim();
                if !path.is_empty() && std::path::Path::new(path).is_file() {
                    return Some(path.to_string());
                }
            }
        }
    }
    None
}

// ----------------------------------------------------------------------
// Clipboard: ext-data-control-v1 (preferred) or zwlr-data-control-v1
// ----------------------------------------------------------------------

/// Mime types advertised by a data-control offer.
#[derive(Default)]
struct OfferMimes(std::sync::Mutex<Vec<String>>);

/// Text served by our own selection source.
struct SourceText(std::sync::Arc<String>);

const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];

enum DataControlManager {
    Ext(ext_data_control_manager_v1::ExtDataControlManagerV1),
    Wlr(zwlr_data_control_manager_v1::ZwlrDataControlManagerV1),
}

enum DataControlDevice {
    Ext(ext_data_control_device_v1::ExtDataControlDeviceV1),
    Wlr(zwlr_data_control_device_v1::ZwlrDataControlDeviceV1),
}

enum DataControlSource {
    Ext(ext_data_control_source_v1::ExtDataControlSourceV1),
    Wlr(zwlr_data_control_source_v1::ZwlrDataControlSourceV1),
}

impl DataControlManager {
    fn bind(globals: &GlobalList, qh: &QueueHandle<BarCrabApp>) -> Option<Self> {
        if let Ok(m) = globals.bind::<ext_data_control_manager_v1::ExtDataControlManagerV1, _, _>(
            qh,
            1..=1,
            (),
        ) {
            info!("Clipboard ring: using ext-data-control-v1");
            return Some(Self::Ext(m));
        }
        if let Ok(m) = globals.bind::<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, _, _>(
            qh,
            1..=2,
            (),
        ) {
            info!("Clipboard ring: using zwlr-data-control-v1");
            return Some(Self::Wlr(m));
        }
        info!("No data-control protocol; clipboard ring will only record BarCrab's own copies");
        None
    }

    fn get_device(
        &self,
        seat: &wl_seat::WlSeat,
        qh: &QueueHandle<BarCrabApp>,
    ) -> DataControlDevice {
        match self {
            Self::Ext(m) => DataControlDevice::Ext(m.get_data_device(seat, qh, ())),
            Self::Wlr(m) => DataControlDevice::Wlr(m.get_data_device(seat, qh, ())),
        }
    }

    fn create_source(
        &self,
        qh: &QueueHandle<BarCrabApp>,
        text: std::sync::Arc<String>,
    ) -> DataControlSource {
        match self {
            Self::Ext(m) => {
                let s = m.create_data_source(qh, SourceText(text));
                for mime in TEXT_MIMES {
                    s.offer(mime.to_string());
                }
                DataControlSource::Ext(s)
            }
            Self::Wlr(m) => {
                let s = m.create_data_source(qh, SourceText(text));
                for mime in TEXT_MIMES {
                    s.offer(mime.to_string());
                }
                DataControlSource::Wlr(s)
            }
        }
    }
}

impl DataControlDevice {
    fn set_selection(&self, src: &DataControlSource) {
        match (self, src) {
            (Self::Ext(d), DataControlSource::Ext(s)) => d.set_selection(Some(s)),
            (Self::Wlr(d), DataControlSource::Wlr(s)) => d.set_selection(Some(s)),
            _ => {}
        }
    }
}

impl DataControlSource {
    fn destroy(&self) {
        match self {
            Self::Ext(s) => s.destroy(),
            Self::Wlr(s) => s.destroy(),
        }
    }
}

/// Pick the best text mime from an offer (skipping password-manager secrets).
fn pick_text_mime(mimes: &[String]) -> Option<String> {
    if mimes
        .iter()
        .any(|m| m == "x-kde-passwordManagerHint" || m.contains("password"))
    {
        return None;
    }
    TEXT_MIMES
        .iter()
        .find(|t| mimes.iter().any(|m| m == *t))
        .map(|t| t.to_string())
}

/// Create a CLOEXEC pipe, returning `(read, write)` owned fds.
fn cloexec_pipe() -> Option<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element array; pipe2 initializes both on success.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return None;
    }
    // SAFETY: both fds were just created by pipe2 and are exclusively owned here.
    unsafe {
        Some((
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        ))
    }
}

/// Read a clipboard pipe on a tiny worker thread (bounded size + time) and report it.
fn read_clipboard_pipe(read: std::os::fd::OwnedFd, tx: channel::Sender<AppEvent>) {
    let _ = std::thread::Builder::new()
        .name("barcrab-clip".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            use std::io::Read;
            let mut file = std::fs::File::from(read);
            let mut buf = Vec::with_capacity(1024);
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut chunk = [0u8; 8192];
            loop {
                if Instant::now() > deadline || buf.len() > crate::clipboard::MAX_ENTRY_BYTES * 2 {
                    break;
                }
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if let Ok(text) = String::from_utf8(buf) {
                let _ = tx.send(AppEvent::ClipboardText(text));
            }
        });
}

/// Serve our own selection text into a requester's fd on a worker thread.
fn serve_clipboard_fd(fd: std::os::fd::OwnedFd, text: std::sync::Arc<String>) {
    let _ = std::thread::Builder::new()
        .name("barcrab-clip-send".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            use std::io::Write;
            let mut file = std::fs::File::from(fd);
            let _ = file.write_all(text.as_bytes());
        });
}

// --- Dispatch: idle inhibit (no events) ---

impl Dispatch<zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, ()> for BarCrabApp {
    fn event(
        _: &mut Self,
        _: &zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
        _: zwp_idle_inhibit_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1, ()> for BarCrabApp {
    fn event(
        _: &mut Self,
        _: &zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
        _: zwp_idle_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

// --- Dispatch: ext-data-control-v1 ---

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for BarCrabApp {
    fn event(
        _: &mut Self,
        _: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _: ext_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for BarCrabApp {
    fn event(
        app: &mut Self,
        dev: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_data_control_device_v1::Event;
        match event {
            Event::Selection { id: Some(offer) } => {
                let mimes = offer
                    .data::<OfferMimes>()
                    .and_then(|m| m.0.lock().ok().map(|g| g.clone()))
                    .unwrap_or_default();
                if let Some(mime) = pick_text_mime(&mimes) {
                    if let Some((read, write)) = cloexec_pipe() {
                        use std::os::fd::AsFd;
                        offer.receive(mime, write.as_fd());
                        drop(write);
                        read_clipboard_pipe(read, app.event_tx.clone());
                    }
                }
                offer.destroy();
            }
            Event::Finished => {
                dev.destroy();
                app.data_device = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(BarCrabApp, ext_data_control_device_v1::ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, OfferMimes::default()),
    ]);
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, OfferMimes> for BarCrabApp {
    fn event(
        _: &mut Self,
        _: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        data: &OfferMimes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            if let Ok(mut g) = data.0.lock() {
                if g.len() < 64 {
                    g.push(mime_type);
                }
            }
        }
    }
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, SourceText> for BarCrabApp {
    fn event(
        app: &mut Self,
        src: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        data: &SourceText,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { fd, .. } => {
                serve_clipboard_fd(fd, data.0.clone());
            }
            ext_data_control_source_v1::Event::Cancelled => {
                src.destroy();
                if matches!(&app.clip_source, Some(DataControlSource::Ext(s)) if s == src) {
                    app.clip_source = None;
                }
            }
            _ => {}
        }
    }
}

// --- Dispatch: zwlr-data-control-v1 ---

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()> for BarCrabApp {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for BarCrabApp {
    fn event(
        app: &mut Self,
        dev: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_data_control_device_v1::Event;
        match event {
            Event::Selection { id: Some(offer) } => {
                let mimes = offer
                    .data::<OfferMimes>()
                    .and_then(|m| m.0.lock().ok().map(|g| g.clone()))
                    .unwrap_or_default();
                if let Some(mime) = pick_text_mime(&mimes) {
                    if let Some((read, write)) = cloexec_pipe() {
                        use std::os::fd::AsFd;
                        offer.receive(mime, write.as_fd());
                        drop(write);
                        read_clipboard_pipe(read, app.event_tx.clone());
                    }
                }
                offer.destroy();
            }
            Event::Finished => {
                dev.destroy();
                app.data_device = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(BarCrabApp, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, OfferMimes::default()),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, OfferMimes> for BarCrabApp {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        data: &OfferMimes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            if let Ok(mut g) = data.0.lock() {
                if g.len() < 64 {
                    g.push(mime_type);
                }
            }
        }
    }
}

impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, SourceText> for BarCrabApp {
    fn event(
        app: &mut Self,
        src: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        data: &SourceText,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { fd, .. } => {
                serve_clipboard_fd(fd, data.0.clone());
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                src.destroy();
                if matches!(&app.clip_source, Some(DataControlSource::Wlr(s)) if s == src) {
                    app.clip_source = None;
                }
            }
            _ => {}
        }
    }
}

// --- Keyboard (Spotlight only; focus is granted only while the launcher is open) ---

impl KeyboardHandler for BarCrabApp {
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
        if matches!(self.state.mode, NotchMode::TrayMenu) {
            self.tray_menu_key(event);
        } else {
            self.launcher_key(event);
        }
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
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
        self.modifiers = modifiers;
    }
}
