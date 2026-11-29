//! Zero-bloat manual CLI parser for daemon startup and `barcrab ctl ...` subcommands.

use std::path::PathBuf;

use crate::ipc::protocol::{
    BrightnessTarget, ControlRequest, DndAction, KbdBacklightAction, ValueChange, VolumeAction,
};

#[derive(Debug, PartialEq, Eq)]
pub enum CliAction {
    RunDaemon { config_path: Option<PathBuf> },
    Control(ControlRequest),
    PrintHelp,
    PrintVersion,
}

pub const HELP_TEXT: &str = r#"BarCrab — Ultra-Lightweight Animated Wayland Dynamic Notch

USAGE:
  barcrab [OPTIONS]
  barcrab ctl <COMMAND>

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
  toggle-hub
  open-network
  open-settings
  dnd                  <toggle | on | off>
  reload
  status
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
        "toggle-hub" | "hub" => Ok(ControlRequest::ToggleHub),
        "open-network" | "network" => Ok(ControlRequest::OpenNetwork),
        "open-settings" | "settings" => Ok(ControlRequest::OpenSettings),
        "dnd" => parse_dnd(rest),
        "reload" => Ok(ControlRequest::Reload),
        "status" => Ok(ControlRequest::Status),
        other => Err(format!(
            "Unknown ctl command `{other}`. Expected: brightness, kbd-backlight, volume, toggle-hub, open-network, open-settings, dnd, reload, status."
        )),
    }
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
    }
}
