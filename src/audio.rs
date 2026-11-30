//! Event-driven PulseAudio/PipeWire audio monitor & controller via `pactl subscribe` (zero polling).
//!
//! Tracks default sink volume/mute, microphone mute, and active output device label,
//! and supports non-blocking volume/mute, mic-mute, and output sink cycling.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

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
    /// Start the reactive `pactl subscribe` listener, non-blocking command worker,
    /// and (when `enable_visualizer` is true) the real-time 5-band spectrum analyzer.
    pub fn start(event_tx: Sender<AppEvent>, enable_visualizer: bool) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCmd>();
        let sink_changed = Arc::new(AtomicBool::new(false));

        let sub_tx = event_tx.clone();
        let sub_flag = Arc::clone(&sink_changed);
        let _ = thread::Builder::new()
            .name("barcrab-audio-sub".into())
            .spawn(move || run_pactl_subscriber(sub_tx, sub_flag));

        let _ = thread::Builder::new()
            .name("barcrab-audio-cmd".into())
            .spawn(move || run_audio_commands(cmd_rx));

        if enable_visualizer {
            let vis_tx = event_tx;
            let vis_flag = sink_changed;
            let _ = thread::Builder::new()
                .name("barcrab-audio-vis".into())
                .spawn(move || run_audio_visualizer(vis_tx, vis_flag));
        }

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

fn run_pactl_subscriber(tx: Sender<AppEvent>, sink_changed: Arc<AtomicBool>) {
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
                if line.to_ascii_lowercase().contains("on server") {
                    sink_changed.store(true, Ordering::Relaxed);
                }
                if is_relevant_pactl_event(&line) {
                    if let Some(snap) = query_audio_snapshot() {
                        if last_state.as_ref() != Some(&snap) {
                            if last_state
                                .as_ref()
                                .is_some_and(|prev| prev.sink_label != snap.sink_label)
                            {
                                sink_changed.store(true, Ordering::Relaxed);
                            }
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

// --- Real-time 5-band PipeWire/PulseAudio spectrum analyzer (zero extra crates, < 5 µs/frame) ---

const VIS_SAMPLE_RATE: f32 = 8000.0;
const VIS_WINDOW_SAMPLES: usize = 256; // 32 ms per frame (~31 Hz)
const VIS_BAND_FREQS: [f32; 5] = [95.0, 250.0, 640.0, 1500.0, 3100.0];

fn resolve_monitor_device() -> String {
    if let Ok(out) = Command::new("pactl")
        .arg("get-default-sink")
        .env("LC_ALL", "C")
        .output()
    {
        if out.status.success() {
            let sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !sink.is_empty() {
                return format!("{sink}.monitor");
            }
        }
    }
    "@DEFAULT_MONITOR@".into()
}

fn spawn_pcm_monitor(device: &str) -> Option<Child> {
    if let Ok(child) = Command::new("parec")
        .args([
            "--device",
            device,
            "--format=s16le",
            "--channels=1",
            "--rate=8000",
            "--latency-msec=32",
            "--raw",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        return Some(child);
    }

    Command::new("pw-record")
        .args([
            "--target=@DEFAULT_MONITOR@",
            "--format=s16",
            "--channels=1",
            "--rate=8000",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Compute 5 normalized frequency-band energies `[0.0..=1.0]` using Goertzel DFT on `samples`.
/// Returns `(bands, rms)` so callers can gate silence cleanly.
pub fn compute_spectrum_bands(samples: &[f32], sample_rate: f32, env: &mut f32) -> ([f32; 5], f32) {
    if samples.is_empty() {
        return ([0.0; 5], 0.0);
    }
    let n = samples.len() as f32;
    let mut sum_sq = 0.0_f32;
    for &s in samples {
        sum_sq += s * s;
    }
    let rms = (sum_sq / n).sqrt();

    // Adaptive AGC envelope: fast attack on loud beats, gentle decay on quiet passages
    if rms > *env {
        *env = *env * 0.45 + rms * 0.55;
    } else {
        *env = (*env * 0.96 + rms * 0.04).max(0.015);
    }
    let norm = (*env).max(0.015);

    // Subtle frequency tilt compensating natural pink-noise music rolloff
    let weights = [0.88_f32, 1.0, 1.18, 1.45, 1.75];
    let mut out = [0.0_f32; 5];

    for (i, (&freq, &w_gain)) in VIS_BAND_FREQS.iter().zip(weights.iter()).enumerate() {
        let omega = std::f32::consts::TAU * freq / sample_rate;
        let coeff = 2.0 * omega.cos();
        let mut s1 = 0.0_f32;
        let mut s2 = 0.0_f32;
        // Apply lightweight Hann window while evaluating Goertzel recurrence
        for (idx, &x) in samples.iter().enumerate() {
            let win = 0.5 - 0.5 * (std::f32::consts::TAU * idx as f32 / n).cos();
            let s0 = x * win + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
        let mag = (power.sqrt() / (n * 0.35)) * w_gain;
        let scaled = (mag / (norm * 2.2)).clamp(0.0, 1.0);
        out[i] = scaled.powf(0.68);
    }
    (out, rms)
}

fn run_audio_visualizer(tx: Sender<AppEvent>, sink_changed: Arc<AtomicBool>) {
    let mut consecutive_failures = 0u32;

    loop {
        sink_changed.store(false, Ordering::Relaxed);
        let device = resolve_monitor_device();
        let Some(mut child) = spawn_pcm_monitor(&device) else {
            info!("Neither `parec` nor `pw-record` found; using fallback equalizer animation");
            return;
        };

        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };

        let mut raw = [0u8; VIS_WINDOW_SAMPLES * 2];
        let mut samples = [0.0_f32; VIS_WINDOW_SAMPLES];
        let mut smoothed = [0.0_f32; 5];
        let mut env = 0.04_f32;
        let mut active = false;
        let mut silent_frames = 0u32;
        let mut received_any = false;

        loop {
            if sink_changed.swap(false, Ordering::Relaxed) {
                debug!("Default audio sink changed; reconnecting spectrum monitor");
                break;
            }
            if stdout.read_exact(&mut raw).is_err() {
                break;
            }
            received_any = true;
            for (i, chunk) in raw.as_chunks::<2>().0.iter().enumerate() {
                let v = i16::from_le_bytes(*chunk);
                samples[i] = v as f32 / 32768.0;
            }

            let (bands, rms) = compute_spectrum_bands(&samples, VIS_SAMPLE_RATE, &mut env);
            if rms < 0.0018 {
                silent_frames = silent_frames.saturating_add(1);
                if active && silent_frames >= 12 {
                    active = false;
                    smoothed = [0.0; 5];
                    let _ = tx.send(AppEvent::AudioSpectrum {
                        bands: [0.0; 5],
                        active: false,
                    });
                } else if active {
                    for s in &mut smoothed {
                        *s *= 0.72;
                    }
                    let _ = tx.send(AppEvent::AudioSpectrum {
                        bands: smoothed,
                        active: true,
                    });
                }
            } else {
                silent_frames = 0;
                active = true;
                for (s, &target) in smoothed.iter_mut().zip(bands.iter()) {
                    // Punchy attack, silky decay
                    let alpha = if target > *s { 0.62 } else { 0.30 };
                    *s += (target - *s) * alpha;
                }
                let _ = tx.send(AppEvent::AudioSpectrum {
                    bands: smoothed,
                    active: true,
                });
            }
        }

        let _ = child.kill();
        let _ = child.wait();

        if active {
            let _ = tx.send(AppEvent::AudioSpectrum {
                bands: [0.0; 5],
                active: false,
            });
        }

        if received_any {
            consecutive_failures = 0;
            thread::sleep(Duration::from_millis(350));
        } else {
            consecutive_failures += 1;
            if consecutive_failures >= 5 {
                debug!("Audio spectrum monitor unavailable after retries; stopping worker");
                return;
            }
            thread::sleep(Duration::from_secs(2));
        }
    }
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

    #[test]
    fn goertzel_detects_target_frequency_band() {
        // 1500 Hz pure sine should peak strongly in band index 3 (1500 Hz)
        let mut samples = [0.0_f32; VIS_WINDOW_SAMPLES];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = (std::f32::consts::TAU * 1500.0 * i as f32 / VIS_SAMPLE_RATE).sin() * 0.5;
        }
        let mut env = 0.05;
        let (bands, rms) = compute_spectrum_bands(&samples, VIS_SAMPLE_RATE, &mut env);
        assert!(rms > 0.3);
        assert!(
            bands[3] > bands[0] && bands[3] > bands[1] && bands[3] > bands[4],
            "expected band 3 to peak for 1500 Hz tone, got {bands:?}"
        );

        // Silence produces near-zero RMS and zero energy
        let silent = [0.0_f32; VIS_WINDOW_SAMPLES];
        let (z_bands, z_rms) = compute_spectrum_bands(&silent, VIS_SAMPLE_RATE, &mut env);
        assert!(z_rms < 1e-6);
        assert!(z_bands.iter().all(|&b| b < 1e-5));
    }
}
