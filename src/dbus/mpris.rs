//! Reactive MPRIS2 (`org.mpris.MediaPlayer2.Player`) observer & controller over `zbus` (zero polling).

use std::collections::HashMap;

use calloop::channel::Sender;
use futures_lite::StreamExt;
use tracing::debug;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

use crate::event::{AppEvent, MediaState};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

/// Tracks the currently active MPRIS bus name so transport commands target the displayed player.
pub struct MprisController {
    active_bus: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl MprisController {
    pub fn new() -> Self {
        Self {
            active_bus: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn active_bus_handle(&self) -> std::sync::Arc<std::sync::Mutex<Option<String>>> {
        std::sync::Arc::clone(&self.active_bus)
    }

    /// Seek to an absolute position: `SetPosition(trackid, pos)` with a relative `Seek` fallback.
    pub async fn set_position(
        &self,
        conn: &Connection,
        track_id: &str,
        position_us: i64,
        current_us: i64,
    ) {
        let target = self.active_bus.lock().ok().and_then(|g| g.clone());
        let Some(bus) = target else {
            return;
        };
        let Ok(dest) = BusName::try_from(bus.as_str()) else {
            return;
        };
        if let Ok(path) = zbus::ObjectPath::try_from(track_id) {
            if conn
                .call_method(
                    Some(dest.clone()),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "SetPosition",
                    &(path, position_us),
                )
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = conn
            .call_method(
                Some(dest),
                MPRIS_PATH,
                Some(MPRIS_PLAYER_IFACE),
                "Seek",
                &(position_us - current_us,),
            )
            .await;
    }

    pub async fn send_player_method(&self, conn: &Connection, method: &str) {
        let target = self.active_bus.lock().ok().and_then(|g| g.clone());
        let Some(bus) = target else {
            return;
        };
        if let Ok(dest) = BusName::try_from(bus.as_str()) {
            let _ = conn
                .call_method(
                    Some(dest),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    method,
                    &(),
                )
                .await;
        }
    }
}

impl Default for MprisController {
    fn default() -> Self {
        Self::new()
    }
}

/// Run the fully reactive MPRIS2 observer task on the session bus.
pub async fn run_mpris_watcher(
    conn: Connection,
    event_tx: Sender<AppEvent>,
    active_bus: std::sync::Arc<std::sync::Mutex<Option<String>>>,
) {
    // 1. Initial discovery of running MPRIS players
    refresh_active_player(&conn, &event_tx, &active_bus).await;

    // 2. Subscribe to MPRIS PropertiesChanged signals + NameOwnerChanged for player join/exit
    let Ok(props_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(PROPERTIES_IFACE)
        .member("PropertiesChanged")
        .path(MPRIS_PATH)
        .build()
    else {
        return;
    };

    let Ok(owner_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .build()
    else {
        return;
    };

    let queue_cap = std::num::NonZeroUsize::new(64);
    let Ok(mut props_stream) = MessageStream::for_match_rule(props_rule, &conn, queue_cap).await
    else {
        return;
    };
    let Ok(mut owner_stream) = MessageStream::for_match_rule(owner_rule, &conn, queue_cap).await
    else {
        return;
    };

    loop {
        let should_refresh = futures_lite::future::or(
            async {
                match props_stream.next().await {
                    Some(Ok(_)) => Some(true),
                    Some(Err(_)) => Some(false),
                    None => None,
                }
            },
            async {
                match owner_stream.next().await {
                    Some(Ok(msg)) => {
                        if let Ok((name, _, _)) =
                            msg.body().deserialize::<(String, String, String)>()
                        {
                            Some(name.starts_with(MPRIS_PREFIX))
                        } else {
                            Some(false)
                        }
                    }
                    Some(Err(_)) => Some(false),
                    None => None,
                }
            },
        )
        .await;

        match should_refresh {
            Some(true) => refresh_active_player(&conn, &event_tx, &active_bus).await,
            Some(false) => {}
            None => break,
        }
    }
}

async fn refresh_active_player(
    conn: &Connection,
    event_tx: &Sender<AppEvent>,
    active_bus: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
) {
    let Ok(dbus) = DBusProxy::new(conn).await else {
        return;
    };
    let Ok(names) = dbus.list_names().await else {
        return;
    };

    let mut players: Vec<String> = names
        .into_iter()
        .map(|n| n.to_string())
        .filter(|n| n.starts_with(MPRIS_PREFIX))
        .collect();
    players.sort();

    let mut best: Option<MediaState> = None;

    for bus_name in players {
        if let Some(state) = query_player(conn, &bus_name).await {
            let better = match &best {
                None => true,
                Some(prev) => state.playing && !prev.playing,
            };
            if better {
                best = Some(state);
            }
            if best.as_ref().is_some_and(|b| b.playing) {
                break;
            }
        }
    }

    let final_state = best.unwrap_or_default();
    if let Ok(mut guard) = active_bus.lock() {
        *guard = if final_state.active {
            Some(final_state.bus_name.clone())
        } else {
            None
        };
    }
    debug!(
        "MPRIS state: active={} playing={} title={:?}",
        final_state.active, final_state.playing, final_state.title
    );
    let _ = event_tx.send(AppEvent::MediaChanged(final_state));
}

async fn query_player(conn: &Connection, bus_name: &str) -> Option<MediaState> {
    let dest = BusName::try_from(bus_name).ok()?;
    let reply = conn
        .call_method(
            Some(dest),
            MPRIS_PATH,
            Some(PROPERTIES_IFACE),
            "GetAll",
            &(MPRIS_PLAYER_IFACE,),
        )
        .await
        .ok()?;

    let props: HashMap<String, OwnedVariant> = reply.body().deserialize().ok()?;

    let status = props
        .get("PlaybackStatus")
        .and_then(variant_as_str)
        .unwrap_or("Stopped");

    let playing = status.eq_ignore_ascii_case("Playing");
    let paused = status.eq_ignore_ascii_case("Paused");
    if !playing && !paused {
        return None;
    }

    let position_us = props.get("Position").and_then(variant_as_i64).unwrap_or(0);

    let meta = props
        .get("Metadata")
        .map(extract_metadata)
        .unwrap_or_default();

    let player_name = bus_name
        .strip_prefix(MPRIS_PREFIX)
        .unwrap_or(bus_name)
        .split('.')
        .next()
        .unwrap_or("Media")
        .to_string();

    Some(MediaState {
        active: true,
        bus_name: bus_name.to_string(),
        player_name,
        title: meta.title,
        artist: meta.artist,
        playing,
        position_us,
        length_us: meta.length_us,
        art_url: meta.art_url,
        track_id: meta.track_id,
    })
}

#[derive(Debug, Default)]
struct TrackMeta {
    title: String,
    artist: String,
    length_us: i64,
    art_url: String,
    track_id: String,
}

fn extract_metadata(meta_var: &OwnedVariant) -> TrackMeta {
    let v: &Variant<'_> = meta_var;
    let Variant::Dict(dict) = v else {
        return TrackMeta::default();
    };

    let mut title = String::new();
    let mut artist = String::new();
    let mut length_us = 0i64;
    let mut art_url = String::new();
    let mut track_id = String::new();

    for (k, val) in dict.iter() {
        let Variant::Str(key_str) = k else {
            continue;
        };
        // Unwrap nested Variant if present
        let inner = unwrap_variant(val);
        match key_str.as_str() {
            "xesam:title" => {
                if let Variant::Str(s) = inner {
                    title = s.to_string();
                }
            }
            "xesam:artist" => match inner {
                Variant::Str(s) => artist = s.to_string(),
                Variant::Array(arr) => {
                    let names: Vec<String> = arr
                        .iter()
                        .filter_map(|item| match unwrap_variant(item) {
                            Variant::Str(s) if !s.is_empty() => Some(s.to_string()),
                            _ => None,
                        })
                        .collect();
                    artist = names.join(", ");
                }
                _ => {}
            },
            "mpris:length" => {
                length_us = variant_ref_as_i64(inner).unwrap_or(0);
            }
            "mpris:artUrl" => {
                if let Variant::Str(s) = inner {
                    art_url = s.to_string();
                }
            }
            "mpris:trackid" => match inner {
                Variant::ObjectPath(p) => track_id = p.to_string(),
                Variant::Str(s) => track_id = s.to_string(),
                _ => {}
            },
            _ => {}
        }
    }

    TrackMeta {
        title,
        artist,
        length_us,
        art_url,
        track_id,
    }
}

fn unwrap_variant<'a>(v: &'a Variant<'a>) -> &'a Variant<'a> {
    match v {
        Variant::Variant(inner) => unwrap_variant(inner),
        other => other,
    }
}

fn variant_as_str(v: &OwnedVariant) -> Option<&str> {
    let r: &Variant<'_> = v;
    match unwrap_variant(r) {
        Variant::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

fn variant_as_i64(v: &OwnedVariant) -> Option<i64> {
    let r: &Variant<'_> = v;
    variant_ref_as_i64(unwrap_variant(r))
}

fn variant_ref_as_i64(v: &Variant<'_>) -> Option<i64> {
    match v {
        Variant::I64(n) => Some(*n),
        Variant::U64(n) => Some(*n as i64),
        Variant::I32(n) => Some(*n as i64),
        Variant::U32(n) => Some(*n as i64),
        Variant::F64(n) => Some(*n as i64),
        _ => None,
    }
}
