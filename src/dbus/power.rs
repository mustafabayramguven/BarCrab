//! System D-Bus integrations for:
//! - `org.freedesktop.UPower.KbdBacklight` (reactive `BrightnessChanged` signals + control)
//! - `org.freedesktop.login1.Session.SetBrightness` (rootless backlight/LED control + `brightnessctl` fallback)
//! - `org.freedesktop.UPower` DisplayDevice battery `PropertiesChanged` signals (zero polling)

use std::collections::HashMap;
use std::process::{Command, Stdio};

use calloop::channel::Sender;
use futures_lite::StreamExt;
use tracing::{debug, info};
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

use crate::event::{AppEvent, BatteryState};

const UPOWER_DEST: &str = "org.freedesktop.UPower";
const UPOWER_KBD_PATH: &str = "/org/freedesktop/UPower/KbdBacklight";
const UPOWER_KBD_IFACE: &str = "org.freedesktop.UPower.KbdBacklight";

const UPOWER_BATTERY_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEVICE_IFACE: &str = "org.freedesktop.UPower.Device";

const LOGIN1_DEST: &str = "org.freedesktop.login1";
const LOGIN1_SESSION_PATH: &str = "/org/freedesktop/login1/session/auto";
const LOGIN1_SESSION_IFACE: &str = "org.freedesktop.login1.Session";

/// Watch `org.freedesktop.UPower.KbdBacklight` reactively over system D-Bus.
pub async fn run_upower_kbd_watcher(sys_conn: Connection, event_tx: Sender<AppEvent>) {
    let max_res = sys_conn
        .call_method(
            Some(UPOWER_DEST),
            UPOWER_KBD_PATH,
            Some(UPOWER_KBD_IFACE),
            "GetMaxBrightness",
            &(),
        )
        .await;

    let Ok(max_reply) = max_res else {
        debug!("UPower KbdBacklight not exposed on system bus");
        return;
    };
    let Ok(max_raw) = max_reply.body().deserialize::<i32>() else {
        return;
    };
    if max_raw <= 0 {
        return;
    }
    let max = max_raw as u32;

    if let Ok(cur_reply) = sys_conn
        .call_method(
            Some(UPOWER_DEST),
            UPOWER_KBD_PATH,
            Some(UPOWER_KBD_IFACE),
            "GetBrightness",
            &(),
        )
        .await
    {
        if let Ok(cur) = cur_reply.body().deserialize::<i32>() {
            info!("Connected to UPower.KbdBacklight ({cur}/{max})");
            let _ = event_tx.send(AppEvent::KbdBacklightChanged {
                level: cur.max(0) as u32,
                max,
                show_osd: false,
            });
        }
    }

    let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(UPOWER_KBD_IFACE)
        .path(UPOWER_KBD_PATH)
        .build()
    else {
        return;
    };

    let Ok(mut stream) =
        MessageStream::for_match_rule(rule, &sys_conn, std::num::NonZeroUsize::new(32)).await
    else {
        return;
    };

    while let Some(msg_res) = stream.next().await {
        let Ok(msg) = msg_res else {
            continue;
        };
        let member = msg
            .header()
            .member()
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();

        let new_level = match member.as_str() {
            "BrightnessChanged" => msg.body().deserialize::<i32>().ok(),
            "BrightnessChangedWithSource" => msg
                .body()
                .deserialize::<(i32, String)>()
                .ok()
                .map(|(lvl, _)| lvl),
            _ => None,
        };

        if let Some(lvl) = new_level {
            let _ = event_tx.send(AppEvent::KbdBacklightChanged {
                level: (lvl.max(0) as u32).min(max),
                max,
                show_osd: true,
            });
        }
    }
}

/// Watch UPower DisplayDevice battery properties reactively over system D-Bus (zero polling).
pub async fn run_upower_battery_watcher(sys_conn: Connection, event_tx: Sender<AppEvent>) {
    query_upower_battery(&sys_conn, &event_tx).await;

    let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path(UPOWER_BATTERY_PATH)
        .build()
    else {
        return;
    };

    let Ok(mut stream) =
        MessageStream::for_match_rule(rule, &sys_conn, std::num::NonZeroUsize::new(32)).await
    else {
        return;
    };

    while let Some(msg_res) = stream.next().await {
        if msg_res.is_ok() {
            query_upower_battery(&sys_conn, &event_tx).await;
        }
    }
}

async fn query_upower_battery(sys_conn: &Connection, event_tx: &Sender<AppEvent>) {
    let Ok(reply) = sys_conn
        .call_method(
            Some(UPOWER_DEST),
            UPOWER_BATTERY_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &(UPOWER_DEVICE_IFACE,),
        )
        .await
    else {
        return;
    };

    let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedVariant>>() else {
        return;
    };

    let is_present = props
        .get("IsPresent")
        .is_some_and(|v| matches!(&**v, Variant::Bool(true)));
    if !is_present {
        return;
    }

    let percent = props
        .get("Percentage")
        .and_then(|v| match &**v {
            Variant::F64(p) => Some(p.round().clamp(0.0, 100.0) as u8),
            _ => None,
        })
        .unwrap_or(100);

    // UPower State: 1 = Charging, 4 = Fully Charged, 5 = Pending Charge
    let state = props
        .get("State")
        .and_then(|v| match &**v {
            Variant::U32(s) => Some(*s),
            _ => None,
        })
        .unwrap_or(0);
    let charging = matches!(state, 1 | 4 | 5);

    let _ = event_tx.send(AppEvent::BatteryChanged(BatteryState {
        present: true,
        percent,
        charging,
    }));
}

/// Set backlight or LED brightness rootlessly via `org.freedesktop.login1.Session.SetBrightness`,
/// automatically falling back to `brightnessctl` if logind rejects or is absent.
pub async fn set_login1_brightness(
    sys_conn: Option<&Connection>,
    subsystem: &str,
    device: &str,
    raw: u32,
) {
    if let Some(conn) = sys_conn {
        let res = conn
            .call_method(
                Some(LOGIN1_DEST),
                LOGIN1_SESSION_PATH,
                Some(LOGIN1_SESSION_IFACE),
                "SetBrightness",
                &(subsystem, device, raw),
            )
            .await;
        if res.is_ok() {
            return;
        }
        debug!("login1.SetBrightness({subsystem}, {device}, {raw}) failed; falling back to brightnessctl");
    }

    spawn_brightnessctl(device, raw);
}

/// Set keyboard backlight preferring `org.freedesktop.UPower.KbdBacklight.SetBrightness`,
/// falling back to `login1("leds", ...)` and finally `brightnessctl`.
pub async fn set_kbd_backlight(
    sys_conn: Option<&Connection>,
    level: u32,
    fallback_device: Option<&str>,
) {
    if let Some(conn) = sys_conn {
        let res = conn
            .call_method(
                Some(UPOWER_DEST),
                UPOWER_KBD_PATH,
                Some(UPOWER_KBD_IFACE),
                "SetBrightness",
                &(level as i32,),
            )
            .await;
        if res.is_ok() {
            return;
        }
        debug!("UPower.KbdBacklight.SetBrightness failed; trying login1/brightnessctl fallback");
    }

    if let Some(dev) = fallback_device {
        set_login1_brightness(sys_conn, "leds", dev, level).await;
    }
}

fn spawn_brightnessctl(device: &str, raw: u32) {
    let _ = Command::new("brightnessctl")
        .args(["-q", "-d", device, "set", &raw.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
