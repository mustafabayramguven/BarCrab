//! Single-threaded lightweight async D-Bus worker (`async-io` + `async-executor` + `zbus`,
//! zero `tokio` overhead) hosting Notifications, MPRIS2, UPower, and logind integrations.

pub mod menu;
pub mod mpris;
pub mod notifications;
pub mod power;
pub mod tray;

use std::sync::Arc;
use std::thread;

use async_executor::LocalExecutor;
use calloop::channel::Sender;
use tracing::{debug, warn};
use zbus::Connection;

use crate::config::Config;
use crate::dbus::mpris::MprisController;
use crate::event::AppEvent;

/// Commands dispatched from the `calloop` UI thread to the single D-Bus worker thread.
#[derive(Debug)]
pub enum DbusCommand {
    MediaPlayPause,
    MediaNext,
    MediaPrevious,
    NotificationAction {
        id: u32,
        action_key: String,
    },
    NotificationClosed {
        id: u32,
        reason: u32,
    },
    TrayAction {
        bus_name: String,
        object_path: String,
        method: &'static str,
        x: i32,
        y: i32,
    },
    SetLogin1Brightness {
        subsystem: &'static str,
        device: String,
        raw: u32,
    },
    SetKbdBacklight {
        level: u32,
        fallback_device: Option<String>,
    },
    MediaSetPosition {
        track_id: String,
        position_us: i64,
        current_us: i64,
    },
    /// Open a tray item's DBusMenu (`AboutToShow(0)`, `opened`, `GetLayout`).
    TrayMenuOpen {
        service: String,
        bus_name: String,
        menu_path: String,
    },
    /// Entering a submenu: `AboutToShow(id)` + `opened`, then re-fetch the layout.
    TrayMenuSubmenu {
        service: String,
        bus_name: String,
        menu_path: String,
        id: i32,
    },
    /// `Event(id, "clicked" | "closed", …)`.
    TrayMenuEvent {
        bus_name: String,
        menu_path: String,
        id: i32,
        event: &'static str,
    },
    /// `org.freedesktop.login1.Manager.{Suspend,Reboot,PowerOff}(interactive = true)`.
    Login1Power {
        method: &'static str,
    },
}

/// Non-blocking handle for invoking D-Bus actions from the `calloop` main loop.
#[derive(Clone)]
pub struct DbusHandle {
    tx: async_channel::Sender<DbusCommand>,
}

impl DbusHandle {
    pub fn start(cfg: &Config, event_tx: Sender<AppEvent>) -> Self {
        let (tx, rx) = async_channel::unbounded::<DbusCommand>();
        let enable_notifications = cfg.notifications.enabled;
        let enable_mpris = cfg.modules.media;
        let enable_tray = cfg.modules.tray;
        let enable_kbd = cfg.brightness.enable_kbd_backlight;
        let enable_battery = cfg.modules.battery;

        let _ = thread::Builder::new()
            .name("barcrab-dbus".into())
            .spawn(move || {
                let ex = LocalExecutor::new();
                async_io::block_on(ex.run(run_dbus_worker(
                    &ex,
                    rx,
                    event_tx,
                    enable_notifications,
                    enable_mpris,
                    enable_tray,
                    enable_kbd,
                    enable_battery,
                )));
            });

        Self { tx }
    }

    pub fn media_play_pause(&self) {
        let _ = self.tx.try_send(DbusCommand::MediaPlayPause);
    }

    pub fn media_next(&self) {
        let _ = self.tx.try_send(DbusCommand::MediaNext);
    }

    pub fn media_previous(&self) {
        let _ = self.tx.try_send(DbusCommand::MediaPrevious);
    }

    pub fn notification_action(&self, id: u32, action_key: &str) {
        let _ = self.tx.try_send(DbusCommand::NotificationAction {
            id,
            action_key: action_key.to_string(),
        });
    }

    pub fn notification_closed(&self, id: u32, reason: u32) {
        let _ = self
            .tx
            .try_send(DbusCommand::NotificationClosed { id, reason });
    }

    pub fn tray_menu_open(&self, service: String, bus_name: String, menu_path: String) {
        let _ = self.tx.try_send(DbusCommand::TrayMenuOpen {
            service,
            bus_name,
            menu_path,
        });
    }

    pub fn tray_menu_submenu(&self, service: String, bus_name: String, menu_path: String, id: i32) {
        let _ = self.tx.try_send(DbusCommand::TrayMenuSubmenu {
            service,
            bus_name,
            menu_path,
            id,
        });
    }

    pub fn tray_menu_event(
        &self,
        bus_name: String,
        menu_path: String,
        id: i32,
        event: &'static str,
    ) {
        let _ = self.tx.try_send(DbusCommand::TrayMenuEvent {
            bus_name,
            menu_path,
            id,
            event,
        });
    }

    pub fn tray_action(
        &self,
        bus_name: String,
        object_path: String,
        method: &'static str,
        x: i32,
        y: i32,
    ) {
        let _ = self.tx.try_send(DbusCommand::TrayAction {
            bus_name,
            object_path,
            method,
            x,
            y,
        });
    }

    pub fn set_login1_brightness(&self, subsystem: &'static str, device: String, raw: u32) {
        let _ = self.tx.try_send(DbusCommand::SetLogin1Brightness {
            subsystem,
            device,
            raw,
        });
    }

    pub fn media_set_position(&self, track_id: String, position_us: i64, current_us: i64) {
        let _ = self.tx.try_send(DbusCommand::MediaSetPosition {
            track_id,
            position_us,
            current_us,
        });
    }

    /// Ask logind to `Suspend`, `Reboot` or `PowerOff` (polkit decides; no root needed).
    pub fn login1_power(&self, method: &'static str) {
        let _ = self.tx.try_send(DbusCommand::Login1Power { method });
    }

    pub fn set_kbd_backlight(&self, level: u32, fallback_device: Option<String>) {
        let _ = self.tx.try_send(DbusCommand::SetKbdBacklight {
            level,
            fallback_device,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_dbus_worker(
    ex: &LocalExecutor<'_>,
    rx: async_channel::Receiver<DbusCommand>,
    event_tx: Sender<AppEvent>,
    enable_notifications: bool,
    enable_mpris: bool,
    enable_tray: bool,
    enable_kbd: bool,
    enable_battery: bool,
) {
    let session_conn = match Connection::session().await {
        Ok(c) => Some(c),
        Err(err) => {
            warn!("Session D-Bus unavailable ({err}); MPRIS, tray & notifications disabled");
            None
        }
    };

    let system_conn = match Connection::system().await {
        Ok(c) => Some(c),
        Err(err) => {
            debug!("System D-Bus unavailable ({err}); UPower & logind D-Bus features skipped");
            None
        }
    };

    let mut owns_notifications = false;
    let mpris_ctrl = Arc::new(MprisController::new());

    if let Some(ref sconn) = session_conn {
        if enable_notifications {
            owns_notifications = notifications::register_daemon(sconn, event_tx.clone()).await;
        }
        if enable_mpris {
            let m_conn = sconn.clone();
            let m_tx = event_tx.clone();
            let active_bus = mpris_ctrl.active_bus_handle();
            ex.spawn(async move {
                mpris::run_mpris_watcher(m_conn, m_tx, active_bus).await;
            })
            .detach();
        }
        if enable_tray {
            let t_conn = sconn.clone();
            let t_tx = event_tx.clone();
            ex.spawn(async move {
                tray::run_tray_host(t_conn, t_tx).await;
            })
            .detach();
        }
    }

    if let Some(ref sys) = system_conn {
        if enable_kbd {
            let k_conn = sys.clone();
            let k_tx = event_tx.clone();
            ex.spawn(async move {
                power::run_upower_kbd_watcher(k_conn, k_tx).await;
            })
            .detach();
        }
        if enable_battery {
            let b_conn = sys.clone();
            let b_tx = event_tx.clone();
            ex.spawn(async move {
                power::run_upower_battery_watcher(b_conn, b_tx).await;
            })
            .detach();
        }
    }

    // Command dispatch loop (sleeps completely on `rx.recv()` when idle -> 0.0% CPU)
    while let Ok(cmd) = rx.recv().await {
        match cmd {
            DbusCommand::MediaPlayPause => {
                if let Some(ref sconn) = session_conn {
                    mpris_ctrl.send_player_method(sconn, "PlayPause").await;
                }
            }
            DbusCommand::MediaNext => {
                if let Some(ref sconn) = session_conn {
                    mpris_ctrl.send_player_method(sconn, "Next").await;
                }
            }
            DbusCommand::MediaPrevious => {
                if let Some(ref sconn) = session_conn {
                    mpris_ctrl.send_player_method(sconn, "Previous").await;
                }
            }
            DbusCommand::NotificationAction { id, action_key } => {
                if owns_notifications {
                    if let Some(ref sconn) = session_conn {
                        notifications::emit_action_invoked(sconn, id, &action_key).await;
                    }
                }
            }
            DbusCommand::NotificationClosed { id, reason } => {
                if owns_notifications {
                    if let Some(ref sconn) = session_conn {
                        notifications::emit_closed(sconn, id, reason).await;
                    }
                }
            }
            DbusCommand::TrayAction {
                bus_name,
                object_path,
                method,
                x,
                y,
            } => {
                if let Some(ref sconn) = session_conn {
                    tray::invoke_tray_action(sconn, &bus_name, &object_path, method, x, y).await;
                }
            }
            DbusCommand::TrayMenuOpen {
                service,
                bus_name,
                menu_path,
            } => {
                let ev = match session_conn {
                    Some(ref sconn) => {
                        menu::about_to_show(sconn, &bus_name, &menu_path, 0).await;
                        menu::send_event(sconn, &bus_name, &menu_path, 0, "opened").await;
                        match menu::fetch_layout(sconn, &bus_name, &menu_path).await {
                            Some(root) if !root.visible_children().is_empty() => {
                                AppEvent::TrayMenuLoaded { service, root }
                            }
                            _ => AppEvent::TrayMenuFailed { service },
                        }
                    }
                    None => AppEvent::TrayMenuFailed { service },
                };
                let _ = event_tx.send(ev);
            }
            DbusCommand::TrayMenuSubmenu {
                service,
                bus_name,
                menu_path,
                id,
            } => {
                if let Some(ref sconn) = session_conn {
                    menu::about_to_show(sconn, &bus_name, &menu_path, id).await;
                    menu::send_event(sconn, &bus_name, &menu_path, id, "opened").await;
                    if let Some(root) = menu::fetch_layout(sconn, &bus_name, &menu_path).await {
                        let _ = event_tx.send(AppEvent::TrayMenuLoaded { service, root });
                    }
                }
            }
            DbusCommand::TrayMenuEvent {
                bus_name,
                menu_path,
                id,
                event,
            } => {
                if let Some(ref sconn) = session_conn {
                    menu::send_event(sconn, &bus_name, &menu_path, id, event).await;
                }
            }
            DbusCommand::SetLogin1Brightness {
                subsystem,
                device,
                raw,
            } => {
                power::set_login1_brightness(system_conn.as_ref(), subsystem, &device, raw).await;
            }
            DbusCommand::SetKbdBacklight {
                level,
                fallback_device,
            } => {
                power::set_kbd_backlight(system_conn.as_ref(), level, fallback_device.as_deref())
                    .await;
            }
            DbusCommand::MediaSetPosition {
                track_id,
                position_us,
                current_us,
            } => {
                if let Some(ref sconn) = session_conn {
                    mpris_ctrl
                        .set_position(sconn, &track_id, position_us, current_us)
                        .await;
                }
            }
            DbusCommand::Login1Power { method } => {
                if let Some(ref sys) = system_conn {
                    let res = sys
                        .call_method(
                            Some("org.freedesktop.login1"),
                            "/org/freedesktop/login1",
                            Some("org.freedesktop.login1.Manager"),
                            method,
                            &(true,),
                        )
                        .await;
                    if let Err(err) = res {
                        warn!("logind {method} failed: {err}");
                    }
                } else {
                    warn!("System D-Bus unavailable; cannot {method}");
                }
            }
        }
    }
}
