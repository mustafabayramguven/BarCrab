//! `org.freedesktop.Notifications` D-Bus daemon implemented with `zbus`.
//!
//! Gracefully handles the case where another notification daemon (dunst, mako, swaync, etc.)
//! already owns `org.freedesktop.Notifications` by logging a clear warning and continuing cleanly.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use calloop::channel::Sender;
use tracing::{info, warn};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::names::WellKnownName;
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection, OwnedVariant, Variant};

use crate::event::{AppEvent, NotificationItem, NotificationUrgency};

pub const NOTIF_BUS_NAME: &str = "org.freedesktop.Notifications";
pub const NOTIF_OBJ_PATH: &str = "/org/freedesktop/Notifications";

struct NotificationDaemon {
    next_id: Arc<AtomicU32>,
    event_tx: Sender<AppEvent>,
}

#[interface(name = "org.freedesktop.Notifications")]
impl NotificationDaemon {
    fn get_capabilities(&self) -> Vec<&'static str> {
        vec!["body", "actions", "persistence"]
    }

    fn get_server_information(&self) -> (&'static str, &'static str, &'static str, &'static str) {
        ("BarCrab", "BarCrab", env!("CARGO_PKG_VERSION"), "1.2")
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        _app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            let v = self.next_id.fetch_add(1, Ordering::Relaxed);
            if v == 0 {
                self.next_id.fetch_add(1, Ordering::Relaxed)
            } else {
                v
            }
        };

        let urgency = extract_urgency(&hints);
        let timeout_ms = if expire_timeout < 0 {
            None
        } else {
            Some(expire_timeout as u64)
        };
        let has_default_action = actions.chunks(2).any(|pair| pair[0] == "default");

        let item = NotificationItem {
            id,
            app_name: app_name.to_string(),
            summary: summary.to_string(),
            body: strip_basic_markup(body),
            urgency,
            timeout_ms,
            has_default_action,
        };
        let _ = self.event_tx.send(AppEvent::NotificationReceived(item));
        id
    }

    fn close_notification(&self, id: u32) {
        let _ = self.event_tx.send(AppEvent::NotificationClosedByClient(id));
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

/// Register the `org.freedesktop.Notifications` object and attempt to claim the bus name
/// without replacing or crashing if another daemon already owns it.
///
/// Returns `true` if BarCrab successfully became the active notification daemon.
pub async fn register_daemon(conn: &Connection, event_tx: Sender<AppEvent>) -> bool {
    let daemon = NotificationDaemon {
        next_id: Arc::new(AtomicU32::new(1)),
        event_tx,
    };

    if let Err(err) = conn.object_server().at(NOTIF_OBJ_PATH, daemon).await {
        warn!("Failed to export notification object at {NOTIF_OBJ_PATH}: {err}");
        return false;
    }

    let dbus_proxy = match DBusProxy::new(conn).await {
        Ok(p) => p,
        Err(err) => {
            warn!("Failed to acquire org.freedesktop.DBus proxy: {err}");
            return false;
        }
    };

    let name = match WellKnownName::try_from(NOTIF_BUS_NAME) {
        Ok(n) => n,
        Err(err) => {
            warn!("Invalid well-known name: {err}");
            return false;
        }
    };

    match dbus_proxy
        .request_name(name, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
            info!("Registered as org.freedesktop.Notifications daemon");
            true
        }
        Ok(RequestNameReply::Exists | RequestNameReply::InQueue) => {
            warn!(
                "Another notification daemon already owns {NOTIF_BUS_NAME}; \
                 continuing cleanly with BarCrab notifications disabled"
            );
            let _ = conn
                .object_server()
                .remove::<NotificationDaemon, _>(NOTIF_OBJ_PATH)
                .await;
            false
        }
        Err(err) => {
            warn!(
                "Could not request {NOTIF_BUS_NAME}: {err}; continuing without notification daemon"
            );
            let _ = conn
                .object_server()
                .remove::<NotificationDaemon, _>(NOTIF_OBJ_PATH)
                .await;
            false
        }
    }
}

/// Emit `NotificationClosed(id, reason)` signal on the session bus if BarCrab owns the service.
pub async fn emit_closed(conn: &Connection, id: u32, reason: u32) {
    if let Ok(emitter) = SignalEmitter::new(conn, NOTIF_OBJ_PATH) {
        let _ = NotificationDaemon::notification_closed(&emitter, id, reason).await;
    }
}

/// Emit `ActionInvoked(id, action_key)` signal on the session bus if BarCrab owns the service.
pub async fn emit_action_invoked(conn: &Connection, id: u32, action_key: &str) {
    if let Ok(emitter) = SignalEmitter::new(conn, NOTIF_OBJ_PATH) {
        let _ = NotificationDaemon::action_invoked(&emitter, id, action_key).await;
    }
}

fn extract_urgency(hints: &HashMap<String, OwnedVariant>) -> NotificationUrgency {
    let Some(val) = hints.get("urgency") else {
        return NotificationUrgency::Normal;
    };
    let v: &Variant<'_> = val;
    let raw = match v {
        Variant::U8(n) => *n,
        Variant::U32(n) => *n as u8,
        Variant::I32(n) => (*n).clamp(0, 2) as u8,
        _ => 1,
    };
    NotificationUrgency::from_u8(raw)
}

/// Strip simple Pango/HTML markup tags (`<b>`, `<i>`, `<a href=...>`) often sent in notification bodies.
fn strip_basic_markup(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_basic_notification_markup() {
        assert_eq!(
            strip_basic_markup("<b>Build succeeded</b> &amp; deployed"),
            "Build succeeded & deployed"
        );
    }
}
