# BarCrab

**BarCrab** is an ultra-lightweight, animated, toolkit-free Wayland Dynamic Notch status bar **and native Wayland lockscreen (`barcrab-lock`)** written in **Rust**, targeting **Hyprland**, **Niri**, **Sway**, **MangoWM**, **dwl**, and generic `zwlr_layer_shell_v1` / `ext-session-lock-v1` compositors (Arch / CachyOS / modern Linux).

## Core Philosophy & Performance

- **Low Memory (hard budget `< 100 MB` RSS):** About 25–50 MB at 2x HiDPI, and about 60–75 MB with the Hub open while the built-in wallpaper engine is showing a picture. Everything is drawn in software into `wl_shm` buffers:
  - `tiny-skia` + `cosmic-text` draw the notch, shell and crab eyes.
  - The Hub's widgets are drawn by [Slint](https://slint.dev) using its **CPU software renderer**.
  - No GTK, Qt, Electron, OpenGL, Vulkan or GPU context is used.
- **`0.0%` Idle CPU & Zero Idle Redraw:** Strictly event-driven on a single-threaded `calloop` main loop. Wayland `wl_surface.frame` callbacks are requested **only** while a spring animation, blink, or live audio spectrum is active and stop the exact millisecond motion settles.
- **Dynamic Input Masking (`wl_region`) & True Click-Through Dodge:** Transparent margins and vacated screen areas pass clicks directly through to underlying windows on every frame.
- **Accurate Damage Tracking:** Submits tight `wl_surface.damage_buffer` regions covering only the animated silhouette, with full pixel-clipped text rendering for zero ghost trails.
- **Spring Physics Motion:** Every width/height morph, horizontal dodge slide, corner radius & concave Bézier wing transition, eye gaze follow, audio bar, opacity cross-fade, progress bar, and OSD pill is driven by a sub-stepped damped harmonic oscillator (`snappy`, `smooth`, `bouncy`, or custom `stiffness`/`damping`).

## What's New in v0.1.9 — the Shell Update

- **New Hub, "A + C" design:** The Hub now looks like a crab shell: the bottom edge is scalloped and two arms hold slider pills, volume on the left and brightness on the right. Four legs hang below the shell as the page tabs: **Ağ**, **Takvim**, **Bildirim** and **Ayarlar**. Inside the shell is a bento card grid:
  - **Media:** cover art, a glow taken from the cover, and a scrub bar.
  - **Quick toggles:** Wi‑Fi, Bluetooth, Do Not Disturb, Caffeine.
  - **Pomodoro ring.**
  - **Small buttons:** Clipboard, Power, Mic, Output.
  - **Footer:** tray icons and telemetry.

  The Hub is written in [Slint](https://slint.dev)'s `.slint` language (`ui/`) and drawn on the CPU with the Inter font built in. The shell and eyes still morph out of the compact notch.
- **Tray right-click menus:** BarCrab includes its own `com.canonical.dbusmenu` client, so menus from Electron, Qt and libappindicator apps (Discord, Telegram, Steam, Clash Verge…) open inside the notch:
  - Checkboxes, radio items, separators, disabled items and shortcut labels all work.
  - Submenus open as a page, with ‹ to go back.
  - Keyboard: ↑ ↓ Enter Esc.
- **Built-in wallpaper engine (`[wallpaper] engine = "builtin"`):** BarCrab draws the wallpaper itself on a background layer on every monitor, so swww, hyprpaper and swaybg are not needed:
  - Decodes PNG (streamed) and JPEG.
  - Placement: fill, fit, center or tile.
  - Transitions: **grow** (a circle opening from under the notch), **fade**, **wipe** or none.
  - Slideshow and `barcrab ctl wallpaper …`.
  - Images are decoded in a short-lived helper process. Once a transition ends, the engine uses 0 % CPU.
- **Dodge return:** When the notch dodges aside, it slides back after `dodge_return_secs` (default 8 s). A faint countdown hairline shows the remaining time. The countdown pauses while the cursor is over the notch or over the spot it would return to.

## What's New in v0.1.8 — the Crab Update

- **Concept D crab eyes:** The cat eyes are now oval crab eyes on stalks. In the compact bar they hang below the notch. In the Hub, Spotlight and notification cards the stalks swing 180° so the eyes stand up. They blink by pulling back into their sockets, fold down under DND, and have new moods: happy, worried and alert.
- **RAM/CPU crab arms:** The edge meters are now two crab arms hanging from the notch's corners. Each arm fills like a gauge, and its pincer opens wider as load rises. Click an arm to open telemetry.
- **Notch Spotlight (`barcrab ctl launcher`):** The crab opens its mouth into a command palette, and its pincers grip the selected row.
  - **Apps:** Fuzzy search over `.desktop` apps, Turkish-aware (`ı/i`, `ş/s`…), with frecency and desktop actions.
  - **`=` calculator:** Shop-style `%`, decimal comma, functions and constants, plus history.
  - **`>` commands:** Runs `barcrab ctl` actions.
  - **Clipboard ring:** Browse past copies.
  - **Power menu:** Destructive actions need a second Enter within 3 s.
  - **Focus:** The keyboard is grabbed only while Spotlight is open.
- **Media:** Album art from MPRIS `artUrl` (local files, or http via `curl`), an ambient glow from the cover's dominant color, and a drag-to-seek scrubber (`SetPosition`). While music plays, the compact notch shows the cover and title.
- **Tools:**
  - **Caffeine:** Uses `zwp_idle_inhibit_manager_v1` and can run for a set time (`barcrab ctl caffeine 2h`).
  - **Pomodoro / countdown pill:** A progress ring in the notch; Focus is followed by an automatic Break.
  - **Quick-tool tiles:** In the Hub.
- **Clipboard ring:** Keeps your last 25 text copies, in RAM only. Uses `ext-data-control-v1`, falling back to `zwlr-data-control-v1`. Supports pins, skips copies that password managers mark as secret, and can paste back through Spotlight.
- **Chameleon mode (`[tools] chameleon = true`):** Picks accent and surface colors from your wallpaper using median-cut written in pure Rust, with a WCAG contrast guard. The theme change animates with a spring.
- **Multi-monitor:** `output = "follow"` moves the notch to the focused monitor (Hyprland/Niri). `output = "all"` mirrors it on every monitor; each mirror uses one reusable shm buffer.
- **More companion lines:** The crab's questions now depend on context: CPU/RAM/battery, caffeine, timers, music, charging, unread notifications, clipboard, time of day and weekday.

## Features

- **Right-Click Horizontal Dodge (True Click-Through):**
  - Right-click the notch to smoothly slide it horizontally away from your cursor (`Left` or `Right` with configurable `dodge_edge_padding`, default `20px`) so browser tabs or window toolbar buttons beneath the top-center notch become immediately clickable.
  - Right-click again while docked on a side to return smoothly to `Center` (default `dodge_mode = "away_and_center"`, or set `dodge_mode = "cycle"` for `Center → Right → Left → Center`).
  - Preserves System Tray right-click context menus, Notification right-click dismiss, and left-click expand/poke. Eyes glance subtly with slide inertia and keep tracking the cursor accurately from the new dodged position.
  - Expanded Hub and Notification cards automatically clamp inside screen edges when dodged. Bind compositor hotkeys via `barcrab dodge left|right|center|toggle`.
- **Native Wayland Lockscreen (`barcrab-lock` / `barcrab lock`):**
  - Implements `ext-session-lock-v1` for **Hyprland, Niri, Sway, MangoWM, dwl** with full multi-monitor support, live hotplug coverage (newly plugged monitors are locked immediately), `xkbcommon` keyboard input (Turkish Q, dead keys, UTF-8, `Backspace`, `Ctrl+W`, `Ctrl+U`, `Esc`, `Enter`, Caps Lock indicator), and clean `unlock_and_destroy` teardown.
  - **Real Async Linux PAM Authentication:** Runs on a dedicated worker thread via dynamic `libpam.so.0` loading (zero C dev headers required, `barcrab-lock` → `login` fallback), with volatile memory zeroization of password buffers and zero password logging.
  - **Crab-Eye Choreography (Shared Concept D Eye Engine):**
    - **Lock-In:** Eyes smoothly scale down from the top-center notch into the upper-center lock stage.
    - **Idle:** Calm oval crab eyes on stalks that breathe and blink, then wander around the stage every few seconds. Before a long trip they duck into their sockets and pop back up somewhere else.
    - **Typing Privacy Mode:** First keypress immediately averts gaze hard up-left or up-right with tilted head and innocent half-lids (*"totally not watching"*).
    - **Sneaky Peek:** Pausing while characters are in the field (~2s, configurable) makes the eyes slyly dart down toward the password capsule; the next keypress snaps them guiltily away to the opposite corner!
    - **Authenticating / Wrong Password / Unlock Success:** Centered pulse while verifying; suspicious furrowed feline squint + horizontal pill shake + crimson halo on wrong password; warm crescent `⌒ ⌒` happy blink & glide back up to the top notch on unlock.
  - **Hyprlock-Inspired Config (`~/.config/barcrab/lock.toml`):** Supports `solid`, `image`, and live `screenshot_blur` (`zwlr_screencopy_manager_v1` + 3-pass box blur with automatic `solid` fallback), plus clock, date, eye scale, and input field styling.
  - **Safe Preview / Windowed Mode:** Run `barcrab-lock --preview` (or `barcrab lock --windowed --preview-password 1234`) to test every animation and state inside a regular Wayland window without locking your session.
- **Compact Idle Notch, Persistent Crab Eyes & RAM/CPU Crab Arms:**
  - **Notch:** Concave cubic Bézier upper wings fused to the top edge.
  - **RAM and CPU crab arms** at the left and right corners. They are spring-animated, use a muted monochrome accent that warms softly under heavy load, and open full telemetry when clicked.
  - **Workspace indicators,** with Hyprland auto-discovery and configurable `min_workspaces`.
  - **Wall-clock aligned clock** that wakes once per minute.
  - **Compact System Tray icons** and a real audio-reactive equalizer.
  - **Contextual status pills:** muted audio, low battery, unread notification badge, DND, caffeine, timer, now playing.
  - **Persistent Crab Eyes (`[companion]`):** White oval capsule eyes with a dark horizontal pupil band and a small catchlight, on swinging stalks. They are never hidden:
    - In the compact bar they **hang** below the notch.
    - In the **Hub, Spotlight, notifications and OSD** they **stand up**.
    - They follow your cursor, blink by pulling back into their sockets, and fold their stalks down under Do Not Disturb.
    - They brighten after a finished Pomodoro, look worried at an armed power action, and perk up on incoming notifications.
    - Now and then they ask a short question that fits the moment (click the eyes or run `barcrab ctl poke`).
- **Real-Time Audio-Reactive Equalizer:** Lightweight pure-Rust 5-band Goertzel DFT streaming `@DEFAULT_MONITOR@` via `parec` / `pw-record` (zero extra crates, zero events/redraws while silent, automatic reconnect on output sink switch, graceful MPRIS fallback).
- **Native Wayland System Tray (`StatusNotifierWatcher` / SNI):** Pure-`zbus` system tray host & co-host decoding both `IconPixmap` (ARGB32) and theme PNG icons (capped to `24×24`, `< 50 KB` total) with left-click (`Activate`), right-click (`ContextMenu`), middle-click (`SecondaryActivate`), compact notch icons, and an interactive **Tray** strip with hover tooltips in the Hub.
- **Interactive D-Bus Notification Daemon & History:** Built-in `org.freedesktop.Notifications` server over lightweight `zbus` (`async-io`, no `tokio`). Hover pauses auto-dismiss; left-click activates/dismisses; right-click dismisses immediately. All incoming notifications are automatically archived into the **Alerts** history tab (even while DND suppresses popups). Gracefully steps aside with a clear warning if another daemon (`mako`, `dunst`, `swaync`) already owns the name.
- **Expanded Hub (crab shell, Slint):** Hover (configurable dwell delay) or click to expand.
  - **Main page:** Bento grid:
    - MPRIS media card with album art, ambient glow and drag-to-seek.
    - Wi‑Fi / Bluetooth / DND / Caffeine toggles and a Pomodoro ring.
    - Clipboard / Power / Mic mute / output switcher buttons.
    - Tray icons with left click, and right click for the DBusMenu.
    - Live CPU · RAM · ↓↑ · battery line.
  - **Claws:**
    - The left claw holds the **volume** pill: drag, scroll, or click the speaker to mute.
    - The right claw holds the **brightness** pill: internal backlight through `logind`/`brightnessctl`, or the first DDC/CI monitor.
  - **Legs (pages):**
    - **Ağ (Network):** connection card, Wi‑Fi/Bluetooth toggles, rescan, and a clickable `nmcli` network list.
    - **Takvim (Calendar):** Monday-first month grid with ‹ Bugün ›.
    - **Bildirim (Alerts):** scrollable notification history with dismiss and clear-all.
    - **Ayarlar (Settings):**
      - Theme presets, accent swatches, hue and opacity.
      - Animation feel and crab eyes on/off.
      - Monitor (auto / connector / follow focus / all).
      - Wallpaper thumbnails, placement, transition, slideshow and folder browser.
      - DDC/CI monitors and keyboard backlight.
  - **Header:** The bell, settings button and clock also open pages.
- **Transient OSD Morphs:** Automatic smooth horizontal OSD pills for volume, internal display brightness, external DDC/CI displays, and keyboard backlight.
- **Built-in Local Control IPC (`barcrab ctl`):** Bind compositor keys directly to `barcrab` via `$XDG_RUNTIME_DIR/barcrab.sock` with zero racy shell scripts.
- **Live Hot-Reload:** Edit `~/.config/barcrab/config.toml` (or adjust in the built-in Settings tab) and watch colors, monitor binding, geometry, and spring physics morph live.

## Module Architecture

```text
src/
├── lib.rs                  # Shared crate modules (zero duplication between `barcrab` & `barcrab-lock`)
├── main.rs                 # `barcrab` CLI dispatch & daemon entrypoint
├── bin/barcrab_lock.rs     # Standalone `barcrab-lock` binary entrypoint
├── eyes/mod.rs             # Shared Concept D crab-eye engine (stalks, hang/stand flip, moods; bar + lock)
├── launcher/               # Spotlight: state, fuzzy matcher, calculator, `.desktop` scanner & detached spawn
├── clipboard.rs            # RAM-only clipboard ring (25 entries, pins, secret-hint skip)
├── imaging.rs              # PNG/JPEG decode, median-cut palette, WCAG contrast (chameleon + album art)
├── lock/                   # Wayland `ext-session-lock-v1` + `--preview` xdg window, async PAM, blur, choreography
├── cli.rs                  # Zero-bloat CLI parser (`ctl`, `dodge`, `lock`)
├── config.rs               # TOML config schema, presets, auto-generation, inotify hot-reload
├── event.rs                # Unified `AppEvent` enum for `calloop`
├── physics.rs              # Sub-stepped damped harmonic oscillator spring engine
├── state.rs                # State machine, horizontal dodge, 5-tab hub, companion & hit-testing
├── app.rs                  # `calloop` + `smithay-client-toolkit` Wayland host, live monitor & dodge sync
├── telemetry.rs            # Lightweight `/proc/stat`, `/proc/meminfo`, `/proc/net/dev`, battery
├── audio.rs                # Event-driven `pactl subscribe` + 5-band Goertzel real audio spectrum worker
├── network.rs              # On-demand `nmcli` / `bluetoothctl` / `rfkill` worker
├── wallpaper.rs            # Folder scan, native file picker, external `swww`/`hyprpaper`/`swaybg`
├── wallengine/             # Built-in wallpaper engine: streaming PNG/JPEG decode, in-place transitions
├── app_wallpaper.rs        # Background layer surface per monitor, double-buffered transitions, slideshow
├── traymenu.rs             # Open tray menu state (pages, selection, scrolling)
├── ui/                     # Slint Hub host (software renderer, pointer forwarding, state sync)
├── ipc/                    # Non-blocking Unix socket server inside `calloop` + protocol
├── compositor/             # Auto-detecting `CompositorBackend` (Niri, Hyprland + cursor tracking, generic)
├── brightness/             # Internal sysfs, async debounced `ddcutil`, keyboard backlight
├── dbus/menu.rs            # From-scratch com.canonical.dbusmenu client
├── dbus/                   # Single-thread `zbus`/`async-io` Notifications, MPRIS2, SNI System Tray, UPower, logind
└── render/                 # Notch shell, crab arms/pincers (`crab.rs`), Spotlight mouth (`launcher.rs`), widgets
```

## Installation

### Prerequisites (Arch / CachyOS)

```bash
# Build dependencies
sudo pacman -S --needed pkgconf wayland libxkbcommon fontconfig

# Optional runtime tools (gracefully degraded if absent)
sudo pacman -S --needed ddcutil brightnessctl libpulse networkmanager bluez-utils curl wl-clipboard   # swww/hyprpaper only for engine = "external"
```

### Build from Source

```bash
git clone https://github.com/mustafabayramguven/BarCrab.git
cd BarCrab
cargo build --release
sudo install -Dm755 target/release/barcrab /usr/local/bin/barcrab
sudo install -Dm755 target/release/barcrab-lock /usr/local/bin/barcrab-lock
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
    // Spotlight (apps / clipboard / power / calculator)
    Mod+Space   { spawn "barcrab" "ctl" "launcher" "--toggle"; }
    Mod+V       { spawn "barcrab" "ctl" "launcher" "clipboard"; }
    Mod+Escape  { spawn "barcrab" "ctl" "launcher" "power"; }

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

# Spotlight (apps / clipboard / power / calculator)
bind = SUPER, SPACE,  exec, barcrab ctl launcher --toggle
bind = SUPER, V,      exec, barcrab ctl launcher clipboard
bind = SUPER, ESCAPE, exec, barcrab ctl launcher power
bind = SUPER, C,      exec, barcrab ctl launcher --query =

# Tools
bind = SUPER SHIFT, C, exec, barcrab ctl caffeine toggle
bind = SUPER, P,       exec, barcrab ctl timer toggle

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

## CLI Control & Lockscreen Reference

```bash
# Horizontal Dodge (bind to WM keybind or right-click the notch)
barcrab dodge left | right | center | toggle
barcrab ctl dodge left | right | center | toggle

# Native Wayland Lockscreen (standalone `barcrab-lock` or `barcrab lock`)
barcrab-lock                                    # Lock session (ext-session-lock-v1 + Linux PAM)
barcrab lock --preview                          # Safe windowed preview (default password: "1234")
barcrab-lock --windowed --preview-password test # Custom preview password
barcrab-lock --config ~/.config/barcrab/lock.toml

# Daemon Control (`barcrab ctl`)
barcrab ctl brightness internal +5 | -5 | set 70
barcrab ctl brightness external +5 | -5 | set 70 [--bus <N>]
barcrab ctl brightness auto     +5 | -5 | set 70
barcrab ctl kbd-backlight       +1 | -1 | cycle | set <level>
barcrab ctl volume              +5 | -5 | set 60 | toggle-mute | toggle-mic | cycle-sink
barcrab ctl toggle-hub
barcrab ctl open-network
barcrab ctl open-calendar
barcrab ctl open-notifications
barcrab ctl clear-notifications
barcrab ctl open-settings
barcrab ctl set-output          DP-1 | eDP-1 | auto | follow | all
barcrab ctl launcher            [apps | clipboard | commands | power] [--toggle] [--query TEXT]
barcrab ctl caffeine            toggle | on | off | 45m | 2h
barcrab ctl timer               pomodoro | break | 10m | 90s | stop | toggle
barcrab ctl power               lock | suspend | logout | reboot | shutdown   # opens the 2-step menu
barcrab ctl clipboard           show | list | clear
barcrab ctl chameleon           toggle | on | off
barcrab ctl wallpaper           PATH | next | prev | random
barcrab ctl wallpaper           mode fill|fit|center|tile | transition grow|fade|wipe|none
barcrab ctl wallpaper           slideshow 30 | engine builtin|external
barcrab ctl poke
barcrab ctl dnd                 toggle | on | off
barcrab ctl reload
barcrab ctl status
```

## Configuration

On first launch, BarCrab automatically creates `~/.config/barcrab/config.toml` (see [`contrib/config.toml`](contrib/config.toml)) and `barcrab-lock` creates `~/.config/barcrab/lock.toml` (see [`contrib/lock.toml`](contrib/lock.toml); an embedded `[lock]` table inside `config.toml` is also supported as a fallback). Saving changes hot-reloads colors, monitor binding, dimensions, modules, and spring presets live without restarting.

Key sections (`config.toml`):
- `[appearance]` — RGBA hex colors, font family/size, bottom corner radius, concave wing curve size.
- `[geometry]` — Dimensions for the compact, expanded hub, notification, OSD and Spotlight (`launcher_width`) states; `exclusive_zone`, `layer`, target `output` (connector name, `"follow"` or `"all"`), `dodge_mode` (`"away_and_center"` | `"cycle"`), `dodge_edge_padding`, `dodge_return_secs`, and hover dwell/close timings.
- `[animation]` — `preset` (`"snappy"`, `"smooth"`, `"bouncy"`) plus optional custom `stiffness` and `damping`.
- `[notifications]` — Enable/disable daemon, default timeout, `max_body_lines`, `max_history` (default `30`), urgency colors, and `dnd_on_startup`.
- `[brightness]` — Internal backlight toggle/override, `ddcutil` debounce (`150 ms`), step size, extra flags (`--noverify`, `--sleep-multiplier`), manual `[[brightness.external_displays]]`, and keyboard backlight settings.
- `[companion]` — Concept D crab eyes (`enabled`, `track_cursor`, `blink`, `ask_questions`, `question_interval_secs`).
- `[tools]` — `clipboard`, `pomodoro_minutes`, `break_minutes`, `caffeine_minutes`, `chameleon`, `album_art`, `now_playing_morph`.
- `[wallpaper]` — `engine` (`"builtin"` | `"external"`), `directory`, `current`, `mode` (`fill`/`fit`/`center`/`tile`), `transition` (`grow`/`fade`/`wipe`/`none`), `transition_ms`, `fill_color`, `slideshow_minutes`, and `command` (external engine only).
- `[modules]` — Toggle individual modules (`workspaces`, `min_workspaces`, `tray`, `audio_visualizer`, `media`, `network`, `battery`, `telemetry`), `strftime` clock/date formats, and OSD timeout.

Key sections (`lock.toml`):
- `[general]` — `hide_cursor`, `grace_seconds`, `ignore_empty_input`, `pam_service` (`"barcrab-lock"` with automatic `"login"` fallback), `primary_output`, `show_clock_on_secondary`.
- `[background]` — `mode` (`"solid"` | `"image"` | `"screenshot_blur"`), `color`, `image_path`, `blur_radius`, `dim_opacity`.
- `[eyes]` — `enabled`, `scale`, `color`, `pupil_color`, `sneaky_peek`, `sneaky_peek_delay_ms`.
- `[clock]`, `[date]`, `[input_field]` — Typography, pill geometry, focus/error border colors, placeholder, fail message, and `caps_lock_warning`.

## License

BarCrab is [MIT](LICENSE).

- **Hub UI:** The Hub is built with [Slint](https://slint.dev). Slint is used under its Royalty-free Desktop License, which asks for this attribution.

  [![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)
- **Font:** The bundled Inter font (`ui/fonts/`) is © The Inter Project Authors under the [SIL Open Font License 1.1](ui/fonts/Inter-LICENSE.txt).
