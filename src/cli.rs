//! Zero-bloat manual CLI parser for daemon startup and `barcrab ctl ...` subcommands.

use std::path::PathBuf;

use crate::ipc::protocol::{
    BrightnessTarget, ClipboardAction, ControlRequest, DndAction, DodgeAction, KbdBacklightAction,
    SwitchAction, TimerAction, ValueChange, VolumeAction,
};
use crate::lock::{parse_lock_flags, LockCliOptions};

#[derive(Debug, PartialEq, Eq)]
pub enum CliAction {
    RunDaemon { config_path: Option<PathBuf> },
    RunLock(LockCliOptions),
    Control(ControlRequest),
    PrintHelp,
    PrintVersion,
}

pub const HELP_TEXT: &str = r#"BarCrab — Ultra-Lightweight Animated Wayland Dynamic Notch & Lockscreen

USAGE:
  barcrab [OPTIONS]
  barcrab ctl <COMMAND>
  barcrab dodge <left | right | center | toggle>
  barcrab lock [--preview | --windowed] [--preview-password <PASS>] [-c <LOCK_TOML>]

OPTIONS:
  -c, --config <PATH>    Use a custom config.toml path
  -v, --version          Print version and exit
  -h, --help             Print this help message

CONTROL COMMANDS (`barcrab ctl`):
  brightness internal  <+N | -N | set N>
  brightness external  <+N | -N | set N> [--bus <N>]
  brightness auto      <+N | -N | set N>
  kbd-backlight        <+N | -N | cycle | set N>
  volume               <+N | -N | set N | toggle-mute | toggle-mic | cycle-sink>
  dodge                <left | right | center | toggle>
  toggle-hub
  open-network
  open-calendar
  open-notifications
  clear-notifications
  open-settings
  set-output           <MONITOR | auto | follow | all>
  poke
  dnd                  <toggle | on | off>
  launcher             [apps | clipboard | commands | power] [--toggle] [--query TEXT]
  caffeine             [toggle | on | off | <minutes>m | <hours>h]
  timer                <pomodoro | break | <N>m | <N>s | stop | toggle>
  power                <lock | suspend | logout | reboot | shutdown>   (opens the 2-step menu)
  clipboard            <show | list | clear>
  chameleon            <toggle | on | off>
  wallpaper            <PATH | next | prev | random | mode fill|fit|center|tile |
                        transition grow|fade|wipe|none | slideshow MIN | engine builtin|external>
  reload
  status

KEYBINDING EXAMPLES (Hyprland):
  bind = SUPER, SPACE, exec, barcrab ctl launcher --toggle
  bind = SUPER, V,     exec, barcrab ctl launcher clipboard
  bind = SUPER, ESCAPE, exec, barcrab ctl launcher power
  bind = SUPER, C,     exec, barcrab ctl launcher --query =
"#;

pub fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let slice: Vec<&str> = raw.iter().map(String::as_str).collect();
    let args = if slice.len() > 1 { &slice[1..] } else { &[] };

    if args.is_empty() {
        return Ok(CliAction::RunDaemon { config_path: None });
    }

    match args[0] {
        "-h" | "--help" | "help" => return Ok(CliAction::PrintHelp),
        "-v" | "--version" | "version" => return Ok(CliAction::PrintVersion),
        "ctl" => return parse_ctl(&args[1..]).map(CliAction::Control),
        "dodge" => return parse_dodge(&args[1..]).map(CliAction::Control),
        "lock" => return parse_lock_flags(&args[1..]).map(CliAction::RunLock),
        _ => {}
    }

    let mut config_path = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-c" | "--config" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("Missing path after --config".into());
                };
                config_path = Some(PathBuf::from(val));
                i += 2;
            }
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-v" | "--version" => return Ok(CliAction::PrintVersion),
            other => {
                return Err(format!(
                    "Unknown argument `{other}`. Run `barcrab --help` for usage."
                ));
            }
        }
    }

    Ok(CliAction::RunDaemon { config_path })
}

fn parse_ctl(args: &[&str]) -> Result<ControlRequest, String> {
    let Some(&cmd) = args.first() else {
        return Err("Missing ctl subcommand. Run `barcrab --help` for usage.".into());
    };
    let rest = &args[1..];

    match cmd {
        "brightness" => parse_brightness(rest),
        "kbd-backlight" | "kbd" => parse_kbd(rest),
        "volume" | "audio" => parse_volume(rest),
        "dodge" => parse_dodge(rest),
        "toggle-hub" | "hub" => Ok(ControlRequest::ToggleHub),
        "open-network" | "network" => Ok(ControlRequest::OpenNetwork),
        "open-calendar" | "calendar" => Ok(ControlRequest::OpenCalendar),
        "open-notifications" | "notifications" | "alerts" => Ok(ControlRequest::OpenNotifications),
        "clear-notifications" => Ok(ControlRequest::ClearNotifications),
        "open-settings" | "settings" => Ok(ControlRequest::OpenSettings),
        "set-output" | "output" | "monitor" => {
            let Some(&name) = rest.first() else {
                return Err("Expected monitor connector name (e.g. `DP-1`, `eDP-1`) or `auto`".into());
            };
            let output = if name.eq_ignore_ascii_case("auto") {
                String::new()
            } else {
                name.to_string()
            };
            Ok(ControlRequest::SetOutput { output })
        }
        "poke" => Ok(ControlRequest::PokeCompanion),
        "dnd" => parse_dnd(rest),
        "launcher" | "spotlight" | "launch" => {
            let toggle = rest.iter().any(|a| *a == "--toggle" || *a == "toggle");
            let mut query = None;
            let mut positional = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--query" | "-q" => {
                        query = rest.get(i + 1).map(|q| q.to_string());
                        i += 2;
                        continue;
                    }
                    a if a.starts_with("--") || a == "toggle" => {}
                    a => positional.push(a),
                }
                i += 1;
            }
            let tab = positional.first().map(|s| s.to_string());
            if let Some(ref t) = tab {
                if crate::launcher::LauncherTab::from_str_loose(t).is_none() {
                    return Err(format!(
                        "Unknown launcher tab `{t}`. Expected apps, clipboard, commands or power."
                    ));
                }
            }
            Ok(ControlRequest::Launcher { tab, toggle, query })
        }
        "caffeine" | "kafein" => {
            let action = match rest.first().copied() {
                None | Some("toggle") => SwitchAction::Toggle,
                Some("on") => SwitchAction::On,
                Some("off") => SwitchAction::Off,
                Some(d) => SwitchAction::For(
                    parse_duration_secs(d)
                        .map(|s| s.div_ceil(60).max(1))
                        .ok_or_else(|| format!("Invalid caffeine duration `{d}` (e.g. 90m, 2h)"))?,
                ),
            };
            Ok(ControlRequest::Caffeine { action })
        }
        "timer" | "pomodoro" => {
            let action = match rest.first().copied() {
                None if cmd == "pomodoro" => TimerAction::Pomodoro,
                None | Some("toggle") => TimerAction::Toggle,
                Some("pomodoro") | Some("focus") => TimerAction::Pomodoro,
                Some("break") | Some("mola") => TimerAction::Break,
                Some("stop") | Some("cancel") => TimerAction::Stop,
                Some(d) => TimerAction::Countdown(
                    parse_duration_secs(d)
                        .ok_or_else(|| format!("Invalid timer duration `{d}` (e.g. 25m, 90s, 1h)"))?,
                ),
            };
            Ok(ControlRequest::Timer { action })
        }
        "power" => {
            let action = rest.first().copied().unwrap_or("menu").to_string();
            if action != "menu" && crate::launcher::PowerAction::from_str_loose(&action).is_none() {
                return Err(format!(
                    "Unknown power action `{action}`. Expected lock, suspend, logout, reboot, shutdown."
                ));
            }
            Ok(ControlRequest::Power { action })
        }
        "clipboard" | "clip" | "pano" => {
            let action = match rest.first().copied() {
                None | Some("show") => ClipboardAction::Show,
                Some("list") => ClipboardAction::List,
                Some("clear") => ClipboardAction::Clear,
                Some(other) => return Err(format!("Unknown clipboard action `{other}`")),
            };
            Ok(ControlRequest::Clipboard { action })
        }
        "chameleon" | "bukalemun" => {
            let action = match rest.first().copied() {
                None | Some("toggle") => SwitchAction::Toggle,
                Some("on") => SwitchAction::On,
                Some("off") => SwitchAction::Off,
                Some(other) => return Err(format!("Unknown chameleon action `{other}`")),
            };
            Ok(ControlRequest::Chameleon { action })
        }
        "wallpaper" | "wall" | "duvar" => {
            let (action, value) = match rest {
                [] => return Err("wallpaper needs a path or an action (next, prev, random…)".into()),
                [a @ ("next" | "prev" | "random")] => ((*a).to_string(), None),
                [a @ ("mode" | "transition" | "slideshow" | "engine"), v] => {
                    ((*a).to_string(), Some((*v).to_string()))
                }
                [a @ ("mode" | "transition" | "slideshow" | "engine")] => {
                    return Err(format!("wallpaper {a} needs a value"))
                }
                ["set", path] => ("set".to_string(), Some(absolute_path(path))),
                [path] => ("set".to_string(), Some(absolute_path(path))),
                _ => return Err("Usage: barcrab ctl wallpaper <PATH | next | prev | random | mode M | transition T | slideshow MIN | engine E>".into()),
            };
            Ok(ControlRequest::Wallpaper { action, value })
        }
        "reload" => Ok(ControlRequest::Reload),
        "status" => Ok(ControlRequest::Status),
        other => Err(format!(
            "Unknown ctl command `{other}`. Expected: brightness, kbd-backlight, volume, dodge, toggle-hub, open-network, open-calendar, open-notifications, clear-notifications, open-settings, set-output, poke, dnd, launcher, caffeine, timer, power, clipboard, chameleon, wallpaper, reload, status."
        )),
    }
}

/// Parse `25m`, `90s`, `1h`, `1h30m`, `45` (minutes) into seconds.
pub fn parse_duration_secs(raw: &str) -> Option<u32> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Ok(mins) = s.parse::<u32>() {
        return (mins > 0 && mins <= 24 * 60).then(|| mins * 60);
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        total += match c {
            'h' => n * 3600,
            'm' => n * 60,
            's' => n,
            _ => return None,
        };
    }
    if !num.is_empty() {
        return None;
    }
    (total > 0 && total <= 24 * 3600).then_some(total as u32)
}

fn parse_dodge(args: &[&str]) -> Result<ControlRequest, String> {
    let action = match args {
        [] | ["toggle"] => DodgeAction::Toggle,
        ["left"] => DodgeAction::Left,
        ["right"] => DodgeAction::Right,
        ["center"] => DodgeAction::Center,
        _ => return Err("Expected dodge action: `left`, `right`, `center`, or `toggle`".into()),
    };
    Ok(ControlRequest::Dodge { action })
}

fn parse_brightness(args: &[&str]) -> Result<ControlRequest, String> {
    let Some(&scope) = args.first() else {
        return Err("Expected brightness target: internal | external | auto".into());
    };
    let mut rest = &args[1..];
    let mut bus: Option<u8> = None;

    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--bus" || rest[i] == "-b" {
            let Some(&val) = rest.get(i + 1) else {
                return Err("Missing bus number after --bus".into());
            };
            bus = Some(
                val.parse::<u8>()
                    .map_err(|_| format!("Invalid I2C bus number `{val}`"))?,
            );
            i += 2;
        } else if let Some(val) = rest[i].strip_prefix("--bus=") {
            bus = Some(
                val.parse::<u8>()
                    .map_err(|_| format!("Invalid I2C bus number `{val}`"))?,
            );
            i += 1;
        } else {
            positional.push(rest[i]);
            i += 1;
        }
    }
    rest = &positional;

    let target = match scope {
        "internal" => BrightnessTarget::Internal,
        "external" => BrightnessTarget::External { bus },
        "auto" => BrightnessTarget::Auto,
        other => {
            return Err(format!(
                "Invalid brightness target `{other}`. Expected: internal, external, or auto."
            ))
        }
    };

    let change = parse_value_change(rest)?;
    Ok(ControlRequest::Brightness { target, change })
}

fn parse_value_change(args: &[&str]) -> Result<ValueChange, String> {
    match args {
        ["set", val] => {
            let n = val
                .trim_end_matches('%')
                .parse::<u32>()
                .map_err(|_| format!("Invalid value `{val}`"))?;
            Ok(ValueChange::Set(n))
        }
        [delta] => {
            let cleaned = delta.trim_end_matches('%');
            if cleaned.starts_with('+') || cleaned.starts_with('-') {
                let d = cleaned
                    .parse::<i32>()
                    .map_err(|_| format!("Invalid delta `{delta}`"))?;
                Ok(ValueChange::Delta(d))
            } else {
                Err(format!("Expected `+N`, `-N`, or `set N`, got `{delta}`"))
            }
        }
        _ => Err("Expected `+N`, `-N`, or `set N`".into()),
    }
}

fn parse_kbd(args: &[&str]) -> Result<ControlRequest, String> {
    let action = match args {
        ["cycle"] => KbdBacklightAction::Cycle,
        ["set", val] => {
            let n = val
                .parse::<u32>()
                .map_err(|_| format!("Invalid keyboard backlight level `{val}`"))?;
            KbdBacklightAction::Set(n)
        }
        [delta] if delta.starts_with('+') || delta.starts_with('-') => {
            let d = delta
                .parse::<i32>()
                .map_err(|_| format!("Invalid keyboard backlight delta `{delta}`"))?;
            KbdBacklightAction::Delta(d)
        }
        _ => {
            return Err(
                "Expected kbd-backlight action: `+1`, `-1`, `cycle`, or `set <level>`".into(),
            )
        }
    };
    Ok(ControlRequest::KbdBacklight { action })
}

fn parse_volume(args: &[&str]) -> Result<ControlRequest, String> {
    let action = match args {
        ["toggle-mute" | "mute"] => VolumeAction::ToggleMute,
        ["toggle-mic" | "mic-mute"] => VolumeAction::ToggleMicMute,
        ["cycle-sink" | "next-sink"] => VolumeAction::CycleSink,
        ["set", val] => {
            let n = val
                .trim_end_matches('%')
                .parse::<u8>()
                .map_err(|_| format!("Invalid volume `{val}`"))?;
            VolumeAction::Set(n.min(150))
        }
        [delta] if delta.starts_with('+') || delta.starts_with('-') => {
            let d = delta
                .trim_end_matches('%')
                .parse::<i32>()
                .map_err(|_| format!("Invalid volume delta `{delta}`"))?;
            VolumeAction::Delta(d)
        }
        _ => {
            return Err(
                "Expected volume action: `+5`, `-5`, `set <N>`, `toggle-mute`, `toggle-mic`, or `cycle-sink`"
                    .into(),
            )
        }
    };
    Ok(ControlRequest::Volume { action })
}

fn parse_dnd(args: &[&str]) -> Result<ControlRequest, String> {
    let action = match args {
        [] | ["toggle"] => DndAction::Toggle,
        ["on" | "enable"] => DndAction::On,
        ["off" | "disable"] => DndAction::Off,
        _ => return Err("Expected dnd action: `toggle`, `on`, or `off`".into()),
    };
    Ok(ControlRequest::Dnd { action })
}

/// Resolve a user-given path against the caller's working directory (the daemon has its own).
fn absolute_path(raw: &str) -> String {
    let p = std::path::Path::new(raw);
    if p.is_absolute() || raw.starts_with('~') {
        return raw.to_string();
    }
    std::env::current_dir()
        .map(|d| d.join(p).to_string_lossy().to_string())
        .unwrap_or_else(|_| raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_spec_ctl_commands() {
        assert_eq!(
            parse_args(["barcrab", "ctl", "brightness", "internal", "+5"]).unwrap(),
            CliAction::Control(ControlRequest::Brightness {
                target: BrightnessTarget::Internal,
                change: ValueChange::Delta(5),
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "brightness", "internal", "set", "70"]).unwrap(),
            CliAction::Control(ControlRequest::Brightness {
                target: BrightnessTarget::Internal,
                change: ValueChange::Set(70),
            })
        );
        assert_eq!(
            parse_args([
                "barcrab",
                "ctl",
                "brightness",
                "external",
                "-5",
                "--bus",
                "4"
            ])
            .unwrap(),
            CliAction::Control(ControlRequest::Brightness {
                target: BrightnessTarget::External { bus: Some(4) },
                change: ValueChange::Delta(-5),
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "brightness", "auto", "+5"]).unwrap(),
            CliAction::Control(ControlRequest::Brightness {
                target: BrightnessTarget::Auto,
                change: ValueChange::Delta(5),
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "kbd-backlight", "cycle"]).unwrap(),
            CliAction::Control(ControlRequest::KbdBacklight {
                action: KbdBacklightAction::Cycle,
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "volume", "toggle-mute"]).unwrap(),
            CliAction::Control(ControlRequest::Volume {
                action: VolumeAction::ToggleMute,
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "volume", "toggle-mic"]).unwrap(),
            CliAction::Control(ControlRequest::Volume {
                action: VolumeAction::ToggleMicMute,
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "open-settings"]).unwrap(),
            CliAction::Control(ControlRequest::OpenSettings)
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "open-network"]).unwrap(),
            CliAction::Control(ControlRequest::OpenNetwork)
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "toggle-hub"]).unwrap(),
            CliAction::Control(ControlRequest::ToggleHub)
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "open-calendar"]).unwrap(),
            CliAction::Control(ControlRequest::OpenCalendar)
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "open-notifications"]).unwrap(),
            CliAction::Control(ControlRequest::OpenNotifications)
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "clear-notifications"]).unwrap(),
            CliAction::Control(ControlRequest::ClearNotifications)
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "set-output", "DP-1"]).unwrap(),
            CliAction::Control(ControlRequest::SetOutput {
                output: "DP-1".into()
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "set-output", "auto"]).unwrap(),
            CliAction::Control(ControlRequest::SetOutput {
                output: String::new()
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "poke"]).unwrap(),
            CliAction::Control(ControlRequest::PokeCompanion)
        );
        assert_eq!(
            parse_args(["barcrab", "dodge", "left"]).unwrap(),
            CliAction::Control(ControlRequest::Dodge {
                action: DodgeAction::Left,
            })
        );
        assert_eq!(
            parse_args(["barcrab", "ctl", "dodge", "toggle"]).unwrap(),
            CliAction::Control(ControlRequest::Dodge {
                action: DodgeAction::Toggle,
            })
        );
        assert_eq!(
            parse_args([
                "barcrab",
                "lock",
                "--preview",
                "--preview-password",
                "kedi42"
            ])
            .unwrap(),
            CliAction::RunLock(LockCliOptions {
                preview: true,
                preview_password: "kedi42".into(),
                ..LockCliOptions::default()
            })
        );
    }
}
