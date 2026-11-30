//! Wire protocol for local Unix socket control commands (`barcrab ctl ...`).

use serde::{Deserialize, Serialize};

/// Adjustment operation for brightness, volume, or keyboard backlight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "kebab-case")]
pub enum ValueChange {
    Delta(i32),
    Set(u32),
}

/// Target for brightness control commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "kebab-case")]
pub enum BrightnessTarget {
    Internal,
    External { bus: Option<u8> },
    Auto,
}

/// Keyboard backlight control action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "kebab-case")]
pub enum KbdBacklightAction {
    Delta(i32),
    Set(u32),
    Cycle,
}

/// Volume / Audio control action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "kebab-case")]
pub enum VolumeAction {
    Delta(i32),
    Set(u8),
    ToggleMute,
    ToggleMicMute,
    CycleSink,
}

/// Do Not Disturb control action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DndAction {
    Toggle,
    On,
    Off,
}

/// Horizontal dodge control action (`barcrab dodge left|right|center|toggle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DodgeAction {
    Left,
    Right,
    Center,
    Toggle,
}

/// Top-level IPC control request sent by `barcrab ctl ...` / `barcrab dodge ...`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum ControlRequest {
    Brightness {
        target: BrightnessTarget,
        change: ValueChange,
    },
    KbdBacklight {
        action: KbdBacklightAction,
    },
    Volume {
        action: VolumeAction,
    },
    ToggleHub,
    OpenNetwork,
    OpenCalendar,
    OpenNotifications,
    ClearNotifications,
    OpenSettings,
    SetOutput {
        output: String,
    },
    Dodge {
        action: DodgeAction,
    },
    PokeCompanion,
    Dnd {
        action: DndAction,
    },
    Reload,
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_control_requests() {
        let reqs = [
            ControlRequest::Brightness {
                target: BrightnessTarget::External { bus: Some(4) },
                change: ValueChange::Delta(5),
            },
            ControlRequest::Brightness {
                target: BrightnessTarget::Auto,
                change: ValueChange::Set(70),
            },
            ControlRequest::KbdBacklight {
                action: KbdBacklightAction::Cycle,
            },
            ControlRequest::Volume {
                action: VolumeAction::ToggleMute,
            },
            ControlRequest::Volume {
                action: VolumeAction::ToggleMicMute,
            },
            ControlRequest::ToggleHub,
            ControlRequest::OpenNetwork,
            ControlRequest::OpenCalendar,
            ControlRequest::OpenNotifications,
            ControlRequest::ClearNotifications,
            ControlRequest::OpenSettings,
            ControlRequest::SetOutput {
                output: "DP-1".into(),
            },
            ControlRequest::Dodge {
                action: DodgeAction::Left,
            },
            ControlRequest::Dodge {
                action: DodgeAction::Toggle,
            },
            ControlRequest::PokeCompanion,
        ];

        for req in reqs {
            let json = serde_json::to_string(&req).expect("serialize");
            let back: ControlRequest = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(req, back);
        }
    }
}
