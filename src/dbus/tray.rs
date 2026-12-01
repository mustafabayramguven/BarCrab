//! Lightweight native Wayland System Tray (`org.kde.StatusNotifierWatcher` +
//! `org.kde.StatusNotifierItem`) host over `zbus` (zero GTK, zero polling, `< 50 KB` icon cache).
//!
//! Works in two modes seamlessly:
//! 1. **Primary Watcher Mode:** Claims `org.kde.StatusNotifierWatcher` on the session bus
//!    (handling both KDE/Qt bus-name registrations and Ayatana/Electron object-path registrations).
//! 2. **Co-host Fallback Mode:** If another watcher already owns `org.kde.StatusNotifierWatcher`,
//!    registers as a `StatusNotifierHost` and tracks items from the existing watcher reactively.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use calloop::channel::Sender;
use futures_lite::StreamExt;
use tiny_skia::Pixmap;
use tracing::{debug, info, warn};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::names::{BusName, WellKnownName};
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection, MatchRule, MessageStream, OwnedVariant, Variant};

use crate::event::{AppEvent, TrayIconRgba, TrayItem};

const WATCHER_BUS: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";
const ITEM_IFACE: &str = "org.kde.StatusNotifierItem";
const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";
const MAX_ICON_PX: u32 = 24;

#[derive(Debug)]
enum TrayInternalEvent {
    Register {
        bus_name: String,
        object_path: String,
    },
    Unregister {
        service: String,
    },
    RefreshBus {
        bus_name: String,
    },
    OwnerVanished {
        name: String,
    },
}

struct WatcherState {
    items: Mutex<BTreeMap<String, (String, String)>>,
    internal_tx: async_channel::Sender<TrayInternalEvent>,
}

struct StatusNotifierWatcher {
    state: Arc<WatcherState>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl StatusNotifierWatcher {
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let sender = header.sender().map(|s| s.as_str());
        let Some((bus_name, object_path)) = parse_sni_service_id(service, sender) else {
            return;
        };
        let key = format!("{bus_name}{object_path}");
        let inserted = if let Ok(mut map) = self.state.items.lock() {
            map.insert(key.clone(), (bus_name.clone(), object_path.clone()))
                .is_none()
        } else {
            false
        };

        let _ = self
            .state
            .internal_tx
            .try_send(TrayInternalEvent::Register {
                bus_name,
                object_path,
            });
        if inserted {
            let _ = Self::status_notifier_item_registered(&emitter, &key).await;
        }
    }

    async fn register_status_notifier_host(
        &self,
        _service: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let _ = Self::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    async fn registered_status_notifier_items(&self) -> Vec<String> {
        self.state
            .items
            .lock()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    async fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Parse an SNI registration argument into `(bus_name, object_path)`.
///
/// Handles all real-world client formats:
/// - `":1.42"` -> `(":1.42", "/StatusNotifierItem")`
/// - `"/org/ayatana/NotificationItem/discord1"` (with sender `":1.99"`) -> `(":1.99", "/org/ayatana/NotificationItem/discord1")`
/// - `":1.42/org/ayatana/NotificationItem/app"` -> `(":1.42", "/org/ayatana/NotificationItem/app")`
pub fn parse_sni_service_id(raw: &str, sender: Option<&str>) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        let bus = sender?.trim();
        if bus.is_empty() {
            return None;
        }
        return Some((bus.to_string(), trimmed.to_string()));
    }
    if let Some((bus, rest)) = trimmed.split_once('/') {
        if bus.is_empty() {
            return None;
        }
        return Some((bus.to_string(), format!("/{rest}")));
    }
    Some((trimmed.to_string(), "/StatusNotifierItem".to_string()))
}

/// Start the reactive SNI system tray watcher/host task on the session bus.
pub async fn run_tray_host(conn: Connection, event_tx: Sender<AppEvent>) {
    let (internal_tx, internal_rx) = async_channel::unbounded::<TrayInternalEvent>();
    let watcher_state = Arc::new(WatcherState {
        items: Mutex::new(BTreeMap::new()),
        internal_tx: internal_tx.clone(),
    });

    // Claim a StatusNotifierHost-<pid> well-known name so Qt/Electron/Ayatana apps detect a host.
    let host_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
    if let Ok(dbus_proxy) = DBusProxy::new(&conn).await {
        if let Ok(wkn) = WellKnownName::try_from(host_name.as_str()) {
            let _ = dbus_proxy
                .request_name(wkn, RequestNameFlags::DO_NOT_QUEUE)
                .await;
        }
    }

    let owns_watcher = try_register_watcher(&conn, Arc::clone(&watcher_state)).await;

    if !owns_watcher {
        // Co-host mode: register with the existing watcher and pull currently registered items.
        if let Ok(dest) = BusName::try_from(WATCHER_BUS) {
            let _ = conn
                .call_method(
                    Some(dest.clone()),
                    WATCHER_PATH,
                    Some(WATCHER_IFACE),
                    "RegisterStatusNotifierHost",
                    &(host_name.as_str(),),
                )
                .await;

            if let Ok(reply) = conn
                .call_method(
                    Some(dest),
                    WATCHER_PATH,
                    Some(PROPERTIES_IFACE),
                    "Get",
                    &(WATCHER_IFACE, "RegisteredStatusNotifierItems"),
                )
                .await
            {
                if let Ok(val) = reply.body().deserialize::<OwnedVariant>() {
                    if let Variant::Array(arr) = unwrap_variant(&val) {
                        for entry in arr.iter() {
                            if let Variant::Str(s) = unwrap_variant(entry) {
                                if let Some((bus, path)) = parse_sni_service_id(s.as_str(), None) {
                                    let _ = internal_tx.try_send(TrayInternalEvent::Register {
                                        bus_name: bus,
                                        object_path: path,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Subscribe to NameOwnerChanged, StatusNotifierItem update signals, and (if co-host) Watcher signals.
    let queue_cap = std::num::NonZeroUsize::new(64);
    let owner_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .build()
        .ok();
    let item_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(ITEM_IFACE)
        .build()
        .ok();
    let watcher_rule = if !owns_watcher {
        MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(WATCHER_IFACE)
            .build()
            .ok()
    } else {
        None
    };

    let mut owner_stream = match owner_rule {
        Some(r) => MessageStream::for_match_rule(r, &conn, queue_cap)
            .await
            .ok(),
        None => None,
    };
    let mut item_stream = match item_rule {
        Some(r) => MessageStream::for_match_rule(r, &conn, queue_cap)
            .await
            .ok(),
        None => None,
    };
    let mut watcher_stream = match watcher_rule {
        Some(r) => MessageStream::for_match_rule(r, &conn, queue_cap)
            .await
            .ok(),
        None => None,
    };

    let mut resolved_items: BTreeMap<String, TrayItem> = BTreeMap::new();

    loop {
        let ev = futures_lite::future::or(
            async { internal_rx.recv().await.ok() },
            futures_lite::future::or(
                async {
                    match owner_stream.as_mut() {
                        Some(st) => match st.next().await {
                            Some(Ok(msg)) => {
                                if let Ok((name, old_owner, new_owner)) =
                                    msg.body().deserialize::<(String, String, String)>()
                                {
                                    if !old_owner.is_empty() && new_owner.is_empty() {
                                        return Some(TrayInternalEvent::OwnerVanished { name });
                                    }
                                }
                                None
                            }
                            _ => futures_lite::future::pending().await,
                        },
                        None => futures_lite::future::pending().await,
                    }
                },
                futures_lite::future::or(
                    async {
                        match item_stream.as_mut() {
                            Some(st) => match st.next().await {
                                Some(Ok(msg)) => {
                                    let header = msg.header();
                                    let member =
                                        header.member().map(|m| m.as_str()).unwrap_or_default();
                                    if matches!(
                                        member,
                                        "NewIcon"
                                            | "NewAttentionIcon"
                                            | "NewOverlayIcon"
                                            | "NewTitle"
                                            | "NewToolTip"
                                            | "NewStatus"
                                    ) {
                                        if let Some(sender) = header.sender() {
                                            return Some(TrayInternalEvent::RefreshBus {
                                                bus_name: sender.to_string(),
                                            });
                                        }
                                    }
                                    None
                                }
                                _ => futures_lite::future::pending().await,
                            },
                            None => futures_lite::future::pending().await,
                        }
                    },
                    async {
                        match watcher_stream.as_mut() {
                            Some(st) => match st.next().await {
                                Some(Ok(msg)) => {
                                    let header = msg.header();
                                    let member =
                                        header.member().map(|m| m.as_str()).unwrap_or_default();
                                    if let Ok(service) = msg.body().deserialize::<String>() {
                                        if member == "StatusNotifierItemRegistered" {
                                            if let Some((bus, path)) =
                                                parse_sni_service_id(&service, None)
                                            {
                                                return Some(TrayInternalEvent::Register {
                                                    bus_name: bus,
                                                    object_path: path,
                                                });
                                            }
                                        } else if member == "StatusNotifierItemUnregistered" {
                                            return Some(TrayInternalEvent::Unregister { service });
                                        }
                                    }
                                    None
                                }
                                _ => futures_lite::future::pending().await,
                            },
                            None => futures_lite::future::pending().await,
                        }
                    },
                ),
            ),
        )
        .await;

        let Some(ev) = ev else {
            continue;
        };

        let mut changed = false;
        match ev {
            TrayInternalEvent::Register {
                bus_name,
                object_path,
            } => {
                let key = format!("{bus_name}{object_path}");
                if let Some(item) = fetch_tray_item(&conn, &bus_name, &object_path).await {
                    resolved_items.insert(key, item);
                    changed = true;
                }
            }
            TrayInternalEvent::Unregister { service } => {
                if resolved_items.remove(&service).is_some() {
                    changed = true;
                }
            }
            TrayInternalEvent::RefreshBus { bus_name } => {
                let targets: Vec<(String, String, String)> = resolved_items
                    .iter()
                    .filter(|(_, item)| item.bus_name == bus_name)
                    .map(|(k, item)| (k.clone(), item.bus_name.clone(), item.object_path.clone()))
                    .collect();
                for (key, bus, path) in targets {
                    if let Some(updated) = fetch_tray_item(&conn, &bus, &path).await {
                        if resolved_items.get(&key) != Some(&updated) {
                            resolved_items.insert(key, updated);
                            changed = true;
                        }
                    }
                }
            }
            TrayInternalEvent::OwnerVanished { name } => {
                let vanished_keys: Vec<String> = resolved_items
                    .iter()
                    .filter(|(_, item)| item.bus_name == name)
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in vanished_keys {
                    resolved_items.remove(&key);
                    changed = true;
                    if owns_watcher {
                        if let Ok(mut map) = watcher_state.items.lock() {
                            map.remove(&key);
                        }
                        if let Ok(iface_ref) = conn
                            .object_server()
                            .interface::<_, StatusNotifierWatcher>(WATCHER_PATH)
                            .await
                        {
                            let _ = StatusNotifierWatcher::status_notifier_item_unregistered(
                                iface_ref.signal_emitter(),
                                &key,
                            )
                            .await;
                        }
                    }
                }
            }
        }

        if changed {
            let list: Vec<TrayItem> = resolved_items
                .values()
                .filter(|item| !item.status.eq_ignore_ascii_case("Passive"))
                .cloned()
                .collect();
            let _ = event_tx.send(AppEvent::TrayUpdated(list));
        }
    }
}

async fn try_register_watcher(conn: &Connection, state: Arc<WatcherState>) -> bool {
    let watcher = StatusNotifierWatcher { state };
    if let Err(err) = conn.object_server().at(WATCHER_PATH, watcher).await {
        debug!("Could not export StatusNotifierWatcher object: {err}");
        return false;
    }

    let Ok(dbus_proxy) = DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = WellKnownName::try_from(WATCHER_BUS) else {
        return false;
    };

    match dbus_proxy
        .request_name(name, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
            info!("Registered as native org.kde.StatusNotifierWatcher system tray host");
            true
        }
        Ok(RequestNameReply::Exists | RequestNameReply::InQueue) => {
            info!(
                "Another StatusNotifierWatcher already owns {WATCHER_BUS}; attaching as tray host"
            );
            let _ = conn
                .object_server()
                .remove::<StatusNotifierWatcher, _>(WATCHER_PATH)
                .await;
            false
        }
        Err(err) => {
            warn!("Could not claim {WATCHER_BUS}: {err}; attaching as tray host");
            let _ = conn
                .object_server()
                .remove::<StatusNotifierWatcher, _>(WATCHER_PATH)
                .await;
            false
        }
    }
}

async fn fetch_tray_item(conn: &Connection, bus_name: &str, object_path: &str) -> Option<TrayItem> {
    let dest = BusName::try_from(bus_name).ok()?;
    let reply = conn
        .call_method(
            Some(dest),
            object_path,
            Some(PROPERTIES_IFACE),
            "GetAll",
            &(ITEM_IFACE,),
        )
        .await
        .ok()?;

    let props = reply
        .body()
        .deserialize::<HashMap<String, OwnedVariant>>()
        .ok()?;

    let id = prop_str(&props, "Id").unwrap_or_default();
    let title = prop_str(&props, "Title").unwrap_or_default();
    let status = prop_str(&props, "Status").unwrap_or_else(|| "Active".into());
    let icon_name = prop_str(&props, "IconName").unwrap_or_default();
    let icon_theme_path = prop_str(&props, "IconThemePath").unwrap_or_default();
    let item_is_menu = props
        .get("ItemIsMenu")
        .and_then(|v| match unwrap_variant(v) {
            Variant::Bool(b) => Some(*b),
            _ => None,
        })
        .unwrap_or(false);
    let tooltip = extract_tooltip(&props);
    let menu_path = props
        .get("Menu")
        .and_then(|v| match unwrap_variant(v) {
            Variant::ObjectPath(p) => Some(p.as_str().to_string()),
            Variant::Str(s) => Some(s.as_str().to_string()),
            _ => None,
        })
        .filter(|p| p.len() > 1)
        .unwrap_or_default();

    let icon =
        extract_icon_pixmap(&props).or_else(|| load_named_icon_png(&icon_name, &icon_theme_path));

    Some(TrayItem {
        service: format!("{bus_name}{object_path}"),
        bus_name: bus_name.to_string(),
        object_path: object_path.to_string(),
        id,
        title,
        tooltip,
        status,
        item_is_menu,
        menu_path,
        icon,
    })
}

/// Invoke `Activate`, `SecondaryActivate`, or `ContextMenu` on a tray item over D-Bus.
pub async fn invoke_tray_action(
    conn: &Connection,
    bus_name: &str,
    object_path: &str,
    method: &str,
    x: i32,
    y: i32,
) {
    let Ok(dest) = BusName::try_from(bus_name) else {
        return;
    };
    let res = conn
        .call_method(
            Some(dest.clone()),
            object_path,
            Some(ITEM_IFACE),
            method,
            &(x, y),
        )
        .await;
    // Fallback: if Activate is unsupported on menu-only items, try ContextMenu
    if res.is_err() && method == "Activate" {
        let _ = conn
            .call_method(
                Some(dest),
                object_path,
                Some(ITEM_IFACE),
                "ContextMenu",
                &(x, y),
            )
            .await;
    }
}

fn unwrap_variant<'a>(v: &'a Variant<'a>) -> &'a Variant<'a> {
    match v {
        Variant::Variant(inner) => unwrap_variant(inner),
        other => other,
    }
}

fn prop_str(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let v = props.get(key)?;
    match unwrap_variant(v) {
        Variant::Str(s) => Some(s.as_str().to_string()),
        _ => None,
    }
}

fn extract_tooltip(props: &HashMap<String, OwnedVariant>) -> String {
    let Some(v) = props.get("ToolTip") else {
        return String::new();
    };
    if let Variant::Structure(st) = unwrap_variant(v) {
        let fields = st.fields();
        let title = fields
            .get(2)
            .and_then(|f| match unwrap_variant(f) {
                Variant::Str(s) => Some(s.as_str().trim()),
                _ => None,
            })
            .unwrap_or_default();
        if !title.is_empty() {
            return title.to_string();
        }
        let desc = fields
            .get(3)
            .and_then(|f| match unwrap_variant(f) {
                Variant::Str(s) => Some(s.as_str().trim()),
                _ => None,
            })
            .unwrap_or_default();
        if !desc.is_empty() {
            return desc.to_string();
        }
    }
    String::new()
}

fn extract_icon_pixmap(props: &HashMap<String, OwnedVariant>) -> Option<TrayIconRgba> {
    let v = props.get("IconPixmap")?;
    let Variant::Array(arr) = unwrap_variant(v) else {
        return None;
    };

    let mut best: Option<(u32, u32, Vec<u8>)> = None;
    let mut best_score = i32::MAX;

    for entry in arr.iter() {
        let Variant::Structure(st) = unwrap_variant(entry) else {
            continue;
        };
        let fields = st.fields();
        if fields.len() < 3 {
            continue;
        }
        let w = match &fields[0] {
            Variant::I32(n) if *n > 0 && *n <= 512 => *n as u32,
            _ => continue,
        };
        let h = match &fields[1] {
            Variant::I32(n) if *n > 0 && *n <= 512 => *n as u32,
            _ => continue,
        };
        let Variant::Array(bytes_arr) = &fields[2] else {
            continue;
        };
        let expected = (w as usize) * (h as usize) * 4;
        if bytes_arr.len() != expected {
            continue;
        }
        let mut raw = Vec::with_capacity(expected);
        for b in bytes_arr.iter() {
            if let Variant::U8(byte) = b {
                raw.push(*byte);
            }
        }
        if raw.len() != expected {
            continue;
        }
        let score = (w as i32 - 24).abs() + if w < 16 { 40 } else { 0 };
        if score < best_score {
            best_score = score;
            best = Some((w, h, raw));
        }
    }

    let (w, h, raw) = best?;
    argb32_to_premul_rgba_resized(w, h, &raw, MAX_ICON_PX)
}

/// Convert big-endian ARGB32 (`IconPixmap`) into compact premultiplied RGBA (`<= max_dim`).
pub fn argb32_to_premul_rgba_resized(
    w: u32,
    h: u32,
    argb: &[u8],
    max_dim: u32,
) -> Option<TrayIconRgba> {
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if w == 0 || h == 0 || argb.len() != expected {
        return None;
    }

    let mut rgba = vec![0u8; expected];
    let (src_px, _) = argb.as_chunks::<4>();
    let (dst_px, _) = rgba.as_chunks_mut::<4>();
    for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
        let a = src[0] as u16;
        let r = src[1] as u16;
        let g = src[2] as u16;
        let b = src[3] as u16;
        dst[0] = ((r * a + 127) / 255) as u8;
        dst[1] = ((g * a + 127) / 255) as u8;
        dst[2] = ((b * a + 127) / 255) as u8;
        dst[3] = a as u8;
    }

    Some(downscale_premul_rgba(w, h, rgba, max_dim))
}

pub fn downscale_premul_rgba(w: u32, h: u32, pixels: Vec<u8>, max_dim: u32) -> TrayIconRgba {
    if w <= max_dim && h <= max_dim {
        return TrayIconRgba {
            width: w,
            height: h,
            pixels,
        };
    }

    let scale = (max_dim as f32 / w.max(h) as f32).min(1.0);
    let dst_w = ((w as f32 * scale).round() as u32).clamp(1, max_dim);
    let dst_h = ((h as f32 * scale).round() as u32).clamp(1, max_dim);
    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];

    for dy in 0..dst_h {
        let sy0 = (dy * h / dst_h) as usize;
        let sy1 = (((dy + 1) * h).div_ceil(dst_h) as usize)
            .max(sy0 + 1)
            .min(h as usize);
        for dx in 0..dst_w {
            let sx0 = (dx * w / dst_w) as usize;
            let sx1 = (((dx + 1) * w).div_ceil(dst_w) as usize)
                .max(sx0 + 1)
                .min(w as usize);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = (sy * w as usize + sx) * 4;
                    sum[0] += pixels[i] as u32;
                    sum[1] += pixels[i + 1] as u32;
                    sum[2] += pixels[i + 2] as u32;
                    sum[3] += pixels[i + 3] as u32;
                    count += 1;
                }
            }
            let oi = ((dy * dst_w + dx) * 4) as usize;
            let c = count.max(1);
            out[oi] = (sum[0] / c) as u8;
            out[oi + 1] = (sum[1] / c) as u8;
            out[oi + 2] = (sum[2] / c) as u8;
            out[oi + 3] = (sum[3] / c) as u8;
        }
    }

    TrayIconRgba {
        width: dst_w,
        height: dst_h,
        pixels: out,
    }
}

fn load_named_icon_png(icon_name: &str, theme_path: &str) -> Option<TrayIconRgba> {
    let name = icon_name.trim();
    if name.is_empty() {
        return None;
    }

    let path = Path::new(name);
    if path.is_absolute() && path.exists() {
        return decode_png_icon(path);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    let filename = if name.ends_with(".png") {
        name.to_string()
    } else {
        format!("{name}.png")
    };

    if !theme_path.is_empty() {
        let base = PathBuf::from(theme_path);
        candidates.push(base.join(&filename));
        for sz in ["24x24", "32x32", "22x22", "48x48", "16x16"] {
            candidates.push(base.join(sz).join("apps").join(&filename));
            candidates.push(base.join(sz).join("status").join(&filename));
            candidates.push(base.join(sz).join("panel").join(&filename));
        }
    }

    let mut roots = vec![
        PathBuf::from("/usr/share/icons"),
        PathBuf::from("/usr/share/pixmaps"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        roots.insert(0, PathBuf::from(home).join(".local/share/icons"));
    }

    for root in roots {
        candidates.push(root.join(&filename));
        for theme in [
            "hicolor",
            "Papirus-Dark",
            "Papirus",
            "Adwaita",
            "breeze-dark",
        ] {
            let tdir = root.join(theme);
            if !tdir.exists() {
                continue;
            }
            for sz in [
                "24x24", "32x32", "48x48", "22x22", "16x16", "64x64", "128x128",
            ] {
                candidates.push(tdir.join(sz).join("apps").join(&filename));
                candidates.push(tdir.join(sz).join("status").join(&filename));
                candidates.push(tdir.join(sz).join("panel").join(&filename));
            }
        }
    }

    for cand in candidates {
        if cand.is_file() {
            if let Some(icon) = decode_png_icon(&cand) {
                return Some(icon);
            }
        }
    }
    None
}

fn decode_png_icon(path: &Path) -> Option<TrayIconRgba> {
    let bytes = fs::read(path).ok()?;
    let pm = Pixmap::decode_png(&bytes).ok()?;
    Some(downscale_premul_rgba(
        pm.width(),
        pm.height(),
        pm.data().to_vec(),
        MAX_ICON_PX,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_sni_service_id_variants() {
        assert_eq!(
            parse_sni_service_id(":1.42", Some(":1.42")),
            Some((":1.42".into(), "/StatusNotifierItem".into()))
        );
        assert_eq!(
            parse_sni_service_id("/org/ayatana/NotificationItem/discord1", Some(":1.88")),
            Some((
                ":1.88".into(),
                "/org/ayatana/NotificationItem/discord1".into()
            ))
        );
        assert_eq!(
            parse_sni_service_id(":1.55/org/kde/StatusNotifierItem", None),
            Some((":1.55".into(), "/org/kde/StatusNotifierItem".into()))
        );
        assert_eq!(parse_sni_service_id("", Some(":1.1")), None);
    }

    #[test]
    fn converts_and_downscales_argb32_pixmap() {
        // 48x48 solid semi-transparent emerald ARGB32 icon -> downscaled to 24x24 premul RGBA
        let mut argb = Vec::with_capacity(48 * 48 * 4);
        for _ in 0..(48 * 48) {
            argb.extend_from_slice(&[128, 60, 220, 120]);
        }
        let icon = argb32_to_premul_rgba_resized(48, 48, &argb, 24).expect("icon");
        assert_eq!(icon.width, 24);
        assert_eq!(icon.height, 24);
        assert_eq!(icon.pixels.len(), 24 * 24 * 4);
        // Premultiplied alpha check: r ≈ 60*128/255 = 30, g ≈ 110, b ≈ 60, a = 128
        assert!((icon.pixels[0] as i32 - 30).abs() <= 1);
        assert!((icon.pixels[1] as i32 - 110).abs() <= 1);
        assert!((icon.pixels[2] as i32 - 60).abs() <= 1);
        assert_eq!(icon.pixels[3], 128);
    }
}
