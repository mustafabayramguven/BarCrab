# BarCrab

**BarCrab** is an ultra-lightweight, animated, toolkit-free Wayland Dynamic Notch status bar written in **Rust**, targeting **Niri**, **Hyprland**, and generic `zwlr_layer_shell_v1` compositors (Arch / CachyOS / modern Linux).

## Core Philosophy & Performance

- **Ultra-Low Memory (`< 15 MB` RSS):** Pure software rendering to double-buffered `wl_shm` buffers via `tiny-skia` + `cosmic-text`. No GTK, Qt, Iced, Slint, Electron, OpenGL, or Vulkan GPU contexts.
- **`0.0%` Idle CPU & Zero Idle Redraw:** Strictly event-driven on a single-threaded `calloop` main loop. Wayland `wl_surface.frame` callbacks are requested **only** while a spring animation or active indicator is in motion and stop the exact millisecond motion settles.
- **Dynamic Input Masking (`wl_region`):** Transparent margins outside the visible animated notch pass clicks directly through to underlying windows on every frame.
- **Accurate Damage Tracking:** Submits tight `wl_surface.damage_buffer` regions covering only the animated silhouette.
- **Spring Physics Motion:** Every width/height morph, corner radius & concave Bézier wing transition, opacity cross-fade, progress bar, and OSD pill is driven by a sub-stepped damped harmonic oscillator (`snappy`, `smooth`, `bouncy`, or custom `stiffness`/`damping`).

## Features

- **Compact Idle Notch:** Concave cubic Bézier upper wings fused to the top edge, workspace indicators, wall-clock aligned clock (wakes once per minute), and contextual status pills shown only when relevant (playing media equalizer, muted audio, low battery, DND).
- **Interactive D-Bus Notification Daemon:** Built-in `org.freedesktop.Notifications` server over lightweight `zbus` (`async-io`, no `tokio`). Hover pauses auto-dismiss; left-click activates/dismisses; right-click dismisses immediately. Gracefully steps aside with a clear warning if another daemon (`mako`, `dunst`, `swaync`) already owns the name.
- **Expanded Control Hub (`Controls` | `Network` | `Settings` Tabs):** Hover (configurable dwell delay) or click to smoothly expand:
  - **Controls Tab:**
    - **MPRIS2 Media Player:** Track title, artist, Prev / Play-Pause / Next buttons, and progress bar.
    - **Audio Control:** Interactive volume slider, mute toggle, **microphone mute** button, **output sink switcher** (Speakers ↔ Headphones), and mouse wheel scroll anywhere on the notch (reactive `pactl subscribe`, zero polling).
    - **Internal Display Brightness:** Auto-detected `/sys/class/backlight/*` with `inotify` watching and rootless `logind` (`org.freedesktop.login1.Session.SetBrightness`) + `brightnessctl` fallback.
    - **External Monitor Brightness (`ddcutil`):** Dedicated single-threaded async worker with non-blocking startup discovery, per-bus `150 ms` debounce & value coalescing, optimistic spring UI updates, and zero overlapping I2C calls.
    - **Keyboard Backlight:** Supports `org.freedesktop.UPower.KbdBacklight` signals + `/sys/class/leds/*kbd_backlight*` (`inotify` + `logind`/`brightnessctl`), rendering discrete illuminated blocks for multi-step hardware controllers (`0..=3`, etc.).
    - **Live Telemetry & Network Strip (sampled ONLY while Hub is open):** CPU `%`, RAM usage/total, live `↓/↑` network speed (`/proc/net/dev`), active network badge, battery %, active window, and full date.
  - **Network Tab (On-Demand, Zero Idle Polling):**
    - Active Wi-Fi/Ethernet interface, IPv4 address, live `↓/↑` throughput, **Wi-Fi** & **Bluetooth** radio toggles, **Rescan** button, and clickable Wi-Fi network list via `nmcli`.
  - **Settings Tab (Built-in Live Appearance & Wallpaper Panel):**
    - One-click minimalist theme presets (`Obsidian`, `Carbon`, `Frost`, `Sand`, `Sage`), curated restrained accent swatches, live **Tint (Hue)** slider, **Surface Opacity** slider, and **Motion** feel switcher (`Snappy`, `Smooth`, `Bouncy`) — auto-saved to `config.toml`.
    - Direct **Wallpaper Picker** scanning `~/Pictures/Wallpapers` + native file chooser (`Browse`) and instant non-blocking apply via `swww`, `awww`, `hyprpaper`, `swaybg`, or custom command.
- **Transient OSD Morphs:** Automatic smooth horizontal OSD pills for volume, internal display brightness, external DDC/CI displays, and keyboard backlight.
- **Built-in Local Control IPC (`barcrab ctl`):** Bind compositor keys directly to `barcrab` via `$XDG_RUNTIME_DIR/barcrab.sock` with zero racy shell scripts.
- **Live Hot-Reload:** Edit `~/.config/barcrab/config.toml` (or adjust in the built-in Settings tab) and watch colors, geometry, and spring physics morph live.

## Module Architecture

```text
src/
├── main.rs                 # Entrypoint, CLI dispatch, logging
├── cli.rs                  # Zero-bloat CLI parser & `ctl` client
├── config.rs               # TOML config schema, presets, auto-generation, inotify hot-reload
├── event.rs                # Unified `AppEvent` enum for `calloop`
├── physics.rs              # Sub-stepped damped harmonic oscillator spring engine
├── state.rs                # State machine, 3-tab hub state, spring bank & hit-testing
├── app.rs                  # `calloop` + `smithay-client-toolkit` Wayland host
├── telemetry.rs            # On-demand `/proc/stat`, `/proc/meminfo`, `/proc/net/dev`, battery
├── audio.rs                # Event-driven `pactl subscribe` output/mic/sink controller
├── network.rs              # On-demand `nmcli` / `bluetoothctl` / `rfkill` worker
├── wallpaper.rs            # Lazy folder scan, native file picker, `swww`/`hyprpaper`/`swaybg`
├── ipc/                    # Non-blocking Unix socket server inside `calloop` + protocol
├── compositor/             # Auto-detecting `CompositorBackend` (Niri, Hyprland, generic)
├── brightness/             # Internal sysfs, async debounced `ddcutil`, keyboard backlight
├── dbus/                   # Single-thread `zbus`/`async-io` Notifications, MPRIS2, UPower, logind
└── render/                 # Concave Bézier notch shell, `cosmic-text` rasterizer, monochrome widgets
```

## Installation

### Prerequisites (Arch / CachyOS)

```bash
# Build dependencies
sudo pacman -S --needed pkgconf wayland libxkbcommon fontconfig

# Optional runtime tools (gracefully degraded if absent)
sudo pacman -S --needed ddcutil brightnessctl libpulse networkmanager bluez-utils swww
```

### Build from Source

```bash
git clone https://github.com/mustafabayramguven/BarCrab.git
cd BarCrab
cargo build --release
sudo install -Dm755 target/release/barcrab /usr/local/bin/barcrab
```

### Enable as a `systemd` User Service

```bash
install -Dm644 contrib/barcrab.service ~/.config/systemd/user/barcrab.service
systemctl --user daemon-reload
systemctl --user enable --now barcrab.service
```

> If you installed via `cargo install --path .`, change `ExecStart=` in `~/.config/systemd/user/barcrab.service` to `%h/.cargo/bin/barcrab`.

## External Monitor Brightness (`ddcutil`) Setup

To allow rootless DDC/CI communication with external displays over `/dev/i2c-*`:

1. Load the `i2c-dev` kernel module permanently:
   ```bash
   echo "i2c-dev" | sudo tee /etc/modules-load.d/i2c-dev.conf
   sudo modprobe i2c-dev
   ```
2. Add your user to the `i2c` group and ensure udev grants group access:
   ```bash
   sudo usermod -aG i2c "$USER"
   ```
   *(On Arch/CachyOS, installing `ddcutil` automatically installs `/usr/lib/udev/rules.d/60-ddcutil-i2c.rules`.)*
3. Log out and back in, then verify with:
   ```bash
   ddcutil detect --brief
   ```

If `ddcutil` is not installed or permissions are missing, BarCrab logs a single clear diagnostic message and keeps every other feature running smoothly.

## Compositor Keybind Snippets (`barcrab ctl`)

### Niri (`~/.config/niri/config.kdl`)

```kdl
spawn-at-startup "barcrab"

binds {
    // Toggle Expanded Control Hub / Open Settings / Open Network
    Mod+N       { spawn "barcrab" "ctl" "toggle-hub"; }
    Mod+Shift+N { spawn "barcrab" "ctl" "open-settings"; }

    // Audio Volume, Mute, Mic Mute & Output Switcher
    XF86AudioRaiseVolume allow-when-locked=true { spawn "barcrab" "ctl" "volume" "+5"; }
    XF86AudioLowerVolume allow-when-locked=true { spawn "barcrab" "ctl" "volume" "-5"; }
    XF86AudioMute        allow-when-locked=true { spawn "barcrab" "ctl" "volume" "toggle-mute"; }
    XF86AudioMicMute     allow-when-locked=true { spawn "barcrab" "ctl" "volume" "toggle-mic"; }

    // Auto-routed Display Brightness (controls internal or external monitor based on focused output)
    XF86MonBrightnessUp   allow-when-locked=true { spawn "barcrab" "ctl" "brightness" "auto" "+5"; }
    XF86MonBrightnessDown allow-when-locked=true { spawn "barcrab" "ctl" "brightness" "auto" "-5"; }

    // Explicit External Monitor Brightness (optional `--bus <N>`)
    Mod+XF86MonBrightnessUp   { spawn "barcrab" "ctl" "brightness" "external" "+5"; }
    Mod+XF86MonBrightnessDown { spawn "barcrab" "ctl" "brightness" "external" "-5"; }

    // Keyboard Backlight
    XF86KbdBrightnessUp   allow-when-locked=true { spawn "barcrab" "ctl" "kbd-backlight" "+1"; }
    XF86KbdBrightnessDown allow-when-locked=true { spawn "barcrab" "ctl" "kbd-backlight" "-1"; }
    Mod+Shift+B           allow-when-locked=true { spawn "barcrab" "ctl" "kbd-backlight" "cycle"; }
}
```

### Hyprland (`~/.config/hypr/hyprland.conf`)

```ini
exec-once = barcrab

# Toggle Expanded Control Hub / Open Settings
bind = $mainMod, N, exec, barcrab ctl toggle-hub
bind = $mainMod SHIFT, N, exec, barcrab ctl open-settings

# Audio Volume, Mute & Mic
bindel = , XF86AudioRaiseVolume, exec, barcrab ctl volume +5
bindel = , XF86AudioLowerVolume, exec, barcrab ctl volume -5
bindl  = , XF86AudioMute,        exec, barcrab ctl volume toggle-mute
bindl  = , XF86AudioMicMute,     exec, barcrab ctl volume toggle-mic

# Auto-routed Display Brightness (routes to focused monitor)
bindel = , XF86MonBrightnessUp,   exec, barcrab ctl brightness auto +5
bindel = , XF86MonBrightnessDown, exec, barcrab ctl brightness auto -5

# Explicit External Monitor Brightness
bindel = $mainMod, XF86MonBrightnessUp,   exec, barcrab ctl brightness external +5
bindel = $mainMod, XF86MonBrightnessDown, exec, barcrab ctl brightness external -5

# Keyboard Backlight
bindel = , XF86KbdBrightnessUp,   exec, barcrab ctl kbd-backlight +1
bindel = , XF86KbdBrightnessDown, exec, barcrab ctl kbd-backlight -1
bindl  = $mainMod SHIFT, B,       exec, barcrab ctl kbd-backlight cycle
```

## CLI Control Reference

```bash
barcrab ctl brightness internal +5 | -5 | set 70
barcrab ctl brightness external +5 | -5 | set 70 [--bus <N>]
barcrab ctl brightness auto     +5 | -5 | set 70
barcrab ctl kbd-backlight       +1 | -1 | cycle | set <level>
barcrab ctl volume              +5 | -5 | set 60 | toggle-mute | toggle-mic | cycle-sink
barcrab ctl toggle-hub
barcrab ctl open-network
barcrab ctl open-settings
barcrab ctl dnd                 toggle | on | off
barcrab ctl reload
barcrab ctl status
```

## Configuration

On first launch, BarCrab automatically creates `~/.config/barcrab/config.toml` (see [`contrib/config.toml`](contrib/config.toml)). Saving changes hot-reloads colors, dimensions, modules, and spring presets live without restarting.

Key sections:
- `[appearance]` — RGBA hex colors, font family/size, bottom corner radius, concave wing curve size.
- `[geometry]` — Dimensions for compact, expanded hub, notification, and OSD states; `exclusive_zone`, `layer`, optional target `output`, and hover dwell/close timings.
- `[animation]` — `preset` (`"snappy"`, `"smooth"`, `"bouncy"`) plus optional custom `stiffness` and `damping`.
- `[notifications]` — Enable/disable daemon, default timeout, `max_body_lines`, urgency colors, and `dnd_on_startup`.
- `[brightness]` — Internal backlight toggle/override, `ddcutil` debounce (`150 ms`), step size, extra flags (`--noverify`, `--sleep-multiplier`), manual `[[brightness.external_displays]]`, and keyboard backlight settings.
- `[modules]` — Toggle individual modules, `strftime` clock/date formats, equalizer animation toggle, and OSD timeout.

## License

[MIT](LICENSE)
