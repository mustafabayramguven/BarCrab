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

/// Generic on/off/toggle switch used by caffeine & chameleon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "minutes", rename_all = "kebab-case")]
pub enum SwitchAction {
    Toggle,
    On,
    Off,
    /// Turn on for N minutes (caffeine only).
    For(u32),
}

/// Pomodoro / countdown timer action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "seconds", rename_all = "kebab-case")]
pub enum TimerAction {
    Pomodoro,
    Break,
    Countdown(u32),
    Stop,
    Toggle,
}

/// Clipboard ring action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClipboardAction {
    Show,
    List,
    Clear,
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
    /// Open/toggle the Spotlight mouth (`tab`: apps | clipboard | commands | power).
    Launcher {
        tab: Option<String>,
        toggle: bool,
        /// Prefill the search field (e.g. `=` for the calculator, `>` for commands).
        #[serde(default)]
        query: Option<String>,
    },
    Caffeine {
        action: SwitchAction,
    },
    Timer {
        action: TimerAction,
    },
    Power {
        action: String,
    },
    Clipboard {
        action: ClipboardAction,
    },
    Chameleon {
        action: SwitchAction,
    },
    /// Built-in wallpaper engine: `set <path>`, `next`, `prev`, `random`,
    /// `mode <fill|fit|center|tile>`, `transition <grow|fade|wipe|none>`,
    /// `slideshow <minutes>`, `engine <builtin|external>`.
    Wallpaper {
        action: String,
        #[serde(default)]
        value: Option<String>,
    },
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
            ControlRequest::Launcher {
                tab: Some("clipboard".into()),
                toggle: true,
                query: Some("=".into()),
            },
            ControlRequest::Caffeine {
                action: SwitchAction::For(90),
            },
            ControlRequest::Timer {
                action: TimerAction::Countdown(300),
            },
            ControlRequest::Power {
                action: "lock".into(),
            },
            ControlRequest::Clipboard {
                action: ClipboardAction::Clear,
            },
            ControlRequest::Chameleon {
                action: SwitchAction::Toggle,
            },
            ControlRequest::Wallpaper {
                action: "set".into(),
                value: Some("/tmp/a.png".into()),
            },
        ];

        for req in reqs {
            let json = serde_json::to_string(&req).expect("serialize");
            let back: ControlRequest = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(req, back);
        }
    }
}
