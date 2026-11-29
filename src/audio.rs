//! Event-driven PulseAudio/PipeWire audio monitor & controller via `pactl subscribe` (zero polling).
//!
//! Tracks default sink volume/mute, microphone mute, and active output device label,
//! and supports non-blocking volume/mute, mic-mute, and output sink cycling.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

use calloop::channel::Sender;
use tracing::{debug, info, warn};

use crate::event::AppEvent;

#[derive(Debug)]
enum AudioCmd {
    SetVolume(u8),
    ToggleMute,
    ToggleMicMute,
    CycleSink,
}

/// Non-blocking handle for controlling audio output, microphone mute, and output sinks.
#[derive(Clone)]
pub struct AudioController {
    cmd_tx: mpsc::Sender<AudioCmd>,
}

impl AudioController {
    /// Start the reactive `pactl subscribe` listener and non-blocking command worker.
    pub fn start(event_tx: Sender<AppEvent>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCmd>();

        let sub_tx = event_tx.clone();
        let _ = thread::Builder::new()
            .name("barcrab-audio-sub".into())
            .spawn(move || run_pactl_subscriber(sub_tx));

        let _ = thread::Builder::new()
            .name("barcrab-audio-cmd".into())
            .spawn(move || run_audio_commands(cmd_rx));

        Self { cmd_tx }
    }

    pub fn set_volume(&self, percent: u8) {
        let _ = self.cmd_tx.send(AudioCmd::SetVolume(percent.min(150)));
    }

    pub fn toggle_mute(&self) {
        let _ = self.cmd_tx.send(AudioCmd::ToggleMute);
    }

    pub fn toggle_mic_mute(&self) {
        let _ = self.cmd_tx.send(AudioCmd::ToggleMicMute);
    }

    pub fn cycle_sink(&self) {
        let _ = self.cmd_tx.send(AudioCmd::CycleSink);
    }
}

fn run_audio_commands(rx: mpsc::Receiver<AudioCmd>) {
    while let Ok(first) = rx.recv() {
        let mut latest_vol: Option<u8> = None;
        let mut toggle_mute = false;
        let mut toggle_mic = false;
        let mut cycle_sink = false;

        match first {
            AudioCmd::SetVolume(v) => latest_vol = Some(v),
            AudioCmd::ToggleMute => toggle_mute = !toggle_mute,
            AudioCmd::ToggleMicMute => toggle_mic = !toggle_mic,
            AudioCmd::CycleSink => cycle_sink = true,
        }
        while let Ok(next) = rx.try_recv() {
            match next {
                AudioCmd::SetVolume(v) => latest_vol = Some(v),
                AudioCmd::ToggleMute => toggle_mute = !toggle_mute,
                AudioCmd::ToggleMicMute => toggle_mic = !toggle_mic,
                AudioCmd::CycleSink => cycle_sink = true,
            }
        }

        if let Some(vol) = latest_vol {
            let _ = Command::new("pactl")
                .args(["set-sink-volume", "@DEFAULT_SINK@", &format!("{vol}%")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if toggle_mute {
            let _ = Command::new("pactl")
                .args(["set-sink-mute", "@DEFAULT_SINK@", "toggle"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if toggle_mic {
            let _ = Command::new("pactl")
                .args(["set-source-mute", "@DEFAULT_SOURCE@", "toggle"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if cycle_sink {
            cycle_default_sink();
        }
    }
}

fn cycle_default_sink() {
    let Ok(default_out) = Command::new("pactl")
        .arg("get-default-sink")
        .env("LC_ALL", "C")
        .output()
    else {
        return;
    };
    let current = String::from_utf8_lossy(&default_out.stdout)
        .trim()
        .to_string();

    let Ok(list_out) = Command::new("pactl")
        .args(["list", "short", "sinks"])
        .env("LC_ALL", "C")
        .output()
    else {
        return;
    };
    let sinks: Vec<String> = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1).map(String::from))
        .collect();
    if sinks.len() < 2 {
        return;
    }
    let idx = sinks.iter().position(|s| s == &current).unwrap_or(0);
    let next = &sinks[(idx + 1) % sinks.len()];
    let _ = Command::new("pactl")
        .args(["set-default-sink", next])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[derive(PartialEq, Eq)]
struct AudioSnapshot {
    volume: u8,
    muted: bool,
    mic_muted: bool,
    sink_label: String,
}

fn run_pactl_subscriber(tx: Sender<AppEvent>) {
    let mut last_state: Option<AudioSnapshot> = None;
    if let Some(snap) = query_audio_snapshot() {
        let _ = tx.send(AppEvent::AudioChanged {
            volume: snap.volume,
            muted: snap.muted,
            mic_muted: snap.mic_muted,
            sink_label: snap.sink_label.clone(),
            available: true,
            show_osd: false,
        });
        last_state = Some(snap);
    }

    let mut child = match Command::new("pactl")
        .arg("subscribe")
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                info!("`pactl` not found; audio module disabled gracefully");
            } else {
                warn!("Failed to start `pactl subscribe`: {err}");
            }
            return;
        }
    };

    let Some(stdout) = child.stdout.take() else {
        return;
    };
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                debug!("`pactl subscribe` exited");
                break;
            }
            Ok(_) => {
                if is_relevant_pactl_event(&line) {
                    if let Some(snap) = query_audio_snapshot() {
                        if last_state.as_ref() != Some(&snap) {
                            let show_osd = last_state.as_ref().is_some_and(|prev| {
                                prev.volume != snap.volume || prev.muted != snap.muted
                            });
                            let _ = tx.send(AppEvent::AudioChanged {
                                volume: snap.volume,
                                muted: snap.muted,
                                mic_muted: snap.mic_muted,
                                sink_label: snap.sink_label.clone(),
                                available: true,
                                show_osd,
                            });
                            last_state = Some(snap);
                        }
                    }
                }
            }
            Err(err) => {
                debug!("`pactl subscribe` read error: {err}");
                break;
            }
        }
    }

    let _ = child.kill();
    let _ = child.wait();
}

fn is_relevant_pactl_event(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    (lower.contains("on sink") && !lower.contains("sink-input"))
        || (lower.contains("on source") && !lower.contains("source-output"))
        || lower.contains("on server")
}

fn query_audio_snapshot() -> Option<AudioSnapshot> {
    let vol_out = Command::new("pactl")
        .args(["get-sink-volume", "@DEFAULT_SINK@"])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !vol_out.status.success() {
        return None;
    }
    let vol_str = String::from_utf8_lossy(&vol_out.stdout);
    let volume = parse_pactl_volume(&vol_str)?;

    let mute_out = Command::new("pactl")
        .args(["get-sink-mute", "@DEFAULT_SINK@"])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let muted = parse_pactl_mute(&String::from_utf8_lossy(&mute_out.stdout));

    let mic_muted = Command::new("pactl")
        .args(["get-source-mute", "@DEFAULT_SOURCE@"])
        .env("LC_ALL", "C")
        .output()
        .ok()
        .is_some_and(|o| parse_pactl_mute(&String::from_utf8_lossy(&o.stdout)));

    let sink_label = query_short_sink_label();

    Some(AudioSnapshot {
        volume,
        muted,
        mic_muted,
        sink_label,
    })
}

fn query_short_sink_label() -> String {
    let Ok(out) = Command::new("pactl")
        .arg("get-default-sink")
        .env("LC_ALL", "C")
        .output()
    else {
        return "Output".into();
    };
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("bluez") || lower.contains("headphone") || lower.contains("headset") {
        "Headphones".into()
    } else if lower.contains("hdmi") || lower.contains("displayport") {
        "Monitor".into()
    } else if lower.contains("usb") {
        "USB Audio".into()
    } else if !raw.is_empty() {
        "Speakers".into()
    } else {
        "Output".into()
    }
}

/// Parse first percentage value from `pactl get-sink-volume` output.
pub fn parse_pactl_volume(output: &str) -> Option<u8> {
    for token in output.split_whitespace() {
        if let Some(num) = token.strip_suffix('%') {
            if let Ok(v) = num.parse::<u32>() {
                return Some(v.min(150) as u8);
            }
        }
    }
    None
}

/// Parse mute state from `pactl get-sink-mute` output (`Mute: yes` / `Mute: no`).
pub fn parse_pactl_mute(output: &str) -> bool {
    output.to_ascii_lowercase().contains("yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pactl_outputs() {
        let vol_out = "Volume: front-left: 42598 /  65% / -11.24 dB,   front-right: 42598 /  65% / -11.24 dB\n";
        assert_eq!(parse_pactl_volume(vol_out), Some(65));
        assert!(parse_pactl_mute("Mute: yes\n"));
        assert!(!parse_pactl_mute("Mute: no\n"));
        assert!(is_relevant_pactl_event("Event 'change' on sink #42\n"));
        assert!(is_relevant_pactl_event("Event 'change' on source #3\n"));
        assert!(!is_relevant_pactl_event(
            "Event 'change' on sink-input #12\n"
        ));
    }
}
