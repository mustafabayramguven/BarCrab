//! Event-driven PulseAudio/PipeWire audio monitor & controller via `pactl subscribe` (zero polling).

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
}

/// Non-blocking handle for controlling default audio sink volume & mute from the main loop.
#[derive(Clone)]
pub struct AudioController {
    cmd_tx: mpsc::Sender<AudioCmd>,
}

impl AudioController {
    /// Start the reactive `pactl subscribe` listener and non-blocking command worker.
    pub fn start(event_tx: Sender<AppEvent>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCmd>();

        // Listener thread: blocks cleanly on `pactl subscribe` stdout (0.0% idle CPU)
        let sub_tx = event_tx.clone();
        let _ = thread::Builder::new()
            .name("barcrab-audio-sub".into())
            .spawn(move || run_pactl_subscriber(sub_tx));

        // Command worker thread: drains & coalesces rapid slider drags so `pactl` never backs up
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
}

fn run_audio_commands(rx: mpsc::Receiver<AudioCmd>) {
    while let Ok(first) = rx.recv() {
        let mut latest_vol: Option<u8> = None;
        let mut toggle_mute = false;

        match first {
            AudioCmd::SetVolume(v) => latest_vol = Some(v),
            AudioCmd::ToggleMute => toggle_mute = !toggle_mute,
        }
        // Coalesce any queued commands that arrived during the previous pactl invocation
        while let Ok(next) = rx.try_recv() {
            match next {
                AudioCmd::SetVolume(v) => latest_vol = Some(v),
                AudioCmd::ToggleMute => toggle_mute = !toggle_mute,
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
    }
}

fn run_pactl_subscriber(tx: Sender<AppEvent>) {
    // Initial query (no OSD on startup)
    let mut last_state: Option<(u8, bool)> = None;
    if let Some((vol, muted)) = query_default_sink() {
        last_state = Some((vol, muted));
        let _ = tx.send(AppEvent::AudioChanged {
            volume: vol,
            muted,
            available: true,
            show_osd: false,
        });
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
                    if let Some((vol, muted)) = query_default_sink() {
                        if last_state != Some((vol, muted)) {
                            let show_osd = last_state.is_some();
                            last_state = Some((vol, muted));
                            let _ = tx.send(AppEvent::AudioChanged {
                                volume: vol,
                                muted,
                                available: true,
                                show_osd,
                            });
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
    (lower.contains("on sink") && !lower.contains("sink-input")) || lower.contains("on server")
}

fn query_default_sink() -> Option<(u8, bool)> {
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
    let mute_str = String::from_utf8_lossy(&mute_out.stdout);
    let muted = parse_pactl_mute(&mute_str);

    Some((volume, muted))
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
        assert!(!is_relevant_pactl_event(
            "Event 'change' on sink-input #12\n"
        ));
    }
}
