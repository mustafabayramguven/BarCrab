//! Lockscreen state machine, Concept D crab-eye choreography (the eyes wander around
//! the lock stage, hide while you type and peek back), and the secure zeroizing
//! password buffer for `barcrab-lock`.

use std::fmt;
use std::sync::atomic::{compiler_fence, Ordering};
use std::time::{Duration, Instant};

use chrono::Local;

use crate::eyes::{EyePose, EyeStyle};
use crate::lock::config::{LockColors, LockConfig};
use crate::physics::{Spring, SpringParams};

/// Password buffer that deterministically wipes its heap memory with volatile zero writes
/// whenever cleared or dropped, and never exposes its contents via `Debug` or `Display`.
#[derive(Default)]
pub struct SecretBuffer {
    bytes: Vec<u8>,
}

impl SecretBuffer {
    pub fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
        }
    }

    pub fn push_str(&mut self, s: &str) {
        if self.bytes.len().saturating_add(s.len()) <= 256 {
            self.bytes.extend_from_slice(s.as_bytes());
        }
    }

    /// Remove the last UTF-8 scalar character (properly handles multi-byte Turkish/Unicode chars).
    pub fn pop_char(&mut self) -> bool {
        if self.bytes.is_empty() {
            return false;
        }
        // Walk backwards to the UTF-8 character boundary
        let mut idx = self.bytes.len() - 1;
        while idx > 0 && (self.bytes[idx] & 0b1100_0000) == 0b1000_0000 {
            idx -= 1;
        }
        Self::wipe_slice(&mut self.bytes[idx..]);
        self.bytes.truncate(idx);
        true
    }

    /// Delete the trailing word (`Ctrl+W`): trims trailing spaces, then non-space characters.
    pub fn delete_word(&mut self) -> bool {
        if self.bytes.is_empty() {
            return false;
        }
        let s = std::str::from_utf8(&self.bytes).unwrap_or("");
        let mut end = s.len();
        let trimmed_spaces = s[..end].trim_end_matches(|c: char| c.is_whitespace());
        end = trimmed_spaces.len();
        let new_len = trimmed_spaces
            .rfind(|c: char| c.is_whitespace())
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let cut = new_len.min(end);
        Self::wipe_slice(&mut self.bytes[cut..]);
        self.bytes.truncate(cut);
        true
    }

    /// Number of visible UTF-8 characters (used strictly for dot rendering).
    pub fn char_count(&self) -> usize {
        std::str::from_utf8(&self.bytes)
            .map(|s| s.chars().count())
            .unwrap_or(self.bytes.len())
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Produce a freshly owned secret copy to send to the PAM worker (which will also zeroize it).
    pub fn clone_bytes(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    /// Overwrite all active and spare capacity bytes with zeros using volatile stores.
    pub fn clear_and_zeroize(&mut self) {
        Self::wipe_slice(&mut self.bytes);
        self.bytes.clear();
    }

    fn wipe_slice(slice: &mut [u8]) {
        for b in slice.iter_mut() {
            // SAFETY: `b` is a valid mutable reference to an initialized byte inside `slice`.
            unsafe {
                std::ptr::write_volatile(b as *mut u8, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

impl Drop for SecretBuffer {
    fn drop(&mut self) {
        self.clear_and_zeroize();
    }
}

impl fmt::Debug for SecretBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretBuffer([REDACTED; {} chars])", self.char_count())
    }
}

/// Which upper corner the shadow-cat eyes look away toward while pretending not to watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookSide {
    Left,
    Right,
}

impl LookSide {
    pub fn sign(self) -> f32 {
        match self {
            Self::Left => -1.0,
            Self::Right => 1.0,
        }
    }

    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// Expressive choreography state of the Concept B shadow-cat eyes on the lockscreen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockEyePhase {
    /// Smoothly expanding down from the top-center BarCrab notch into the upper-center lockstage.
    LockIn,
    /// Calmly focused on the user with subtle breathing, organic blinking, and light cursor follow.
    Idle,
    /// User is typing: eyes avert sharply toward an upper corner with innocent tilted half-lids.
    TypingLookAway { side: LookSide },
    /// Typing paused with text in field: eyes slyly peek down toward the password capsule!
    SneakyPeek { side: LookSide },
    /// PAM authentication in flight: pupils lock straight ahead with a calm focus pulse.
    Authenticating,
    /// Wrong password: brief suspicious furrowed squint + horizontal pill shake + red/amber glow.
    WrongPassword,
    /// Authentication succeeded: warm crescent `⌒ ⌒` blink & glide back up toward the top notch.
    UnlockSuccess,
}

/// Smooth spring bank animating every visual parameter of the lockscreen.
#[derive(Debug)]
pub struct LockSprings {
    pub eye_scale: Spring,
    pub eye_y_frac: Spring,
    pub look_x: Spring,
    pub look_y: Spring,
    pub sleepy: Spring,
    pub curious: Spring,
    pub suspicious: Spring,
    pub happy: Spring,
    pub head_tilt: Spring,
    pub pupil_scale: Spring,
    pub ui_opacity: Spring,
    pub error_flash: Spring,
    pub input_focus: Spring,
    /// Horizontal wander offset of the crab eyes (`-1..1` of the wander span).
    pub wander_x: Spring,
    /// Vertical wander offset (`-1..1` of a small span).
    pub wander_y: Spring,
}

impl LockSprings {
    pub fn new(target_eye_scale: f32) -> Self {
        let mut s = Self {
            eye_scale: Spring::new(1.15, SpringParams::new(220.0, 24.0)),
            eye_y_frac: Spring::normalized(0.032, SpringParams::new(210.0, 24.0)),
            look_x: Spring::normalized(0.0, SpringParams::new(240.0, 22.0)),
            look_y: Spring::normalized(0.0, SpringParams::new(240.0, 22.0)),
            sleepy: Spring::normalized(0.0, SpringParams::new(220.0, 24.0)),
            curious: Spring::normalized(0.0, SpringParams::new(220.0, 24.0)),
            suspicious: Spring::normalized(0.0, SpringParams::new(260.0, 22.0)),
            happy: Spring::normalized(0.0, SpringParams::new(260.0, 22.0)),
            head_tilt: Spring::new(0.0, SpringParams::new(210.0, 20.0)),
            pupil_scale: Spring::normalized(1.0, SpringParams::new(250.0, 22.0)),
            ui_opacity: Spring::normalized(0.0, SpringParams::new(180.0, 26.0)),
            error_flash: Spring::normalized(0.0, SpringParams::new(260.0, 24.0)),
            input_focus: Spring::normalized(0.0, SpringParams::new(240.0, 24.0)),
            wander_x: Spring::new(0.0, SpringParams::new(26.0, 9.5)),
            wander_y: Spring::new(0.0, SpringParams::new(30.0, 10.0)),
        };
        s.eye_scale.set_target(target_eye_scale);
        s.eye_y_frac.set_target(0.285);
        s.ui_opacity.set_target(1.0);
        s
    }

    pub fn step(&mut self, dt: f32) -> bool {
        let mut active = false;
        active |= self.eye_scale.advance(dt);
        active |= self.eye_y_frac.advance(dt);
        active |= self.look_x.advance(dt);
        active |= self.look_y.advance(dt);
        active |= self.sleepy.advance(dt);
        active |= self.curious.advance(dt);
        active |= self.suspicious.advance(dt);
        active |= self.happy.advance(dt);
        active |= self.head_tilt.advance(dt);
        active |= self.pupil_scale.advance(dt);
        active |= self.ui_opacity.advance(dt);
        active |= self.error_flash.advance(dt);
        active |= self.input_focus.advance(dt);
        active |= self.wander_x.advance(dt);
        active |= self.wander_y.advance(dt);
        active
    }

    pub fn is_animating(&self) -> bool {
        self.eye_scale.is_moving()
            || self.eye_y_frac.is_moving()
            || self.look_x.is_moving()
            || self.look_y.is_moving()
            || self.sleepy.is_moving()
            || self.curious.is_moving()
            || self.suspicious.is_moving()
            || self.happy.is_moving()
            || self.head_tilt.is_moving()
            || self.pupil_scale.is_moving()
            || self.ui_opacity.is_moving()
            || self.error_flash.is_moving()
            || self.input_focus.is_moving()
            || self.wander_x.is_moving()
            || self.wander_y.is_moving()
    }
}

/// Complete live runtime state of `barcrab-lock`.
pub struct LockState {
    pub config: LockConfig,
    pub colors: LockColors,
    pub phase: LockEyePhase,
    pub springs: LockSprings,
    pub password: SecretBuffer,
    pub caps_lock: bool,
    pub preview_mode: bool,
    pub preview_hint: String,
    pub clock_text: String,
    pub date_text: String,
    pub status_message: Option<String>,
    pub failed_attempts: u32,

    /// Subtle pointer coordinates normalized in `-1..=1` (used for gentle gaze follow in `Idle`).
    pub pointer_norm: (f32, f32),
    pub elapsed_secs: f32,
    pub phase_elapsed: f32,
    pub locked_at: Instant,

    /// Last keystroke time (used for sneaky-peek delay detection).
    pub last_typing_at: Option<Instant>,
    pub keystrokes_since_flip: u32,
    pub preferred_look_side: LookSide,

    /// Organic blink animation (`0..1` phase when blinking).
    pub blink_phase: Option<f32>,
    pub next_blink_in: f32,
    /// Horizontal shake timer (seconds remaining) on wrong password.
    pub shake_timer: f32,
    /// Startle impulse (seconds remaining) when caught during `SneakyPeek`.
    pub caught_startle_timer: f32,
    /// Set to `true` once the `UnlockSuccess` glide animation finishes and compositor should unlock.
    pub ready_to_unlock: bool,
    /// Seconds until the idle crab picks a new spot to wander to.
    pub next_wander_in: f32,
    /// Dive progress (`0..1`) while the eyes retract, scuttle to a new spot and pop back up.
    pub dive_phase: Option<f32>,

    rng_state: u64,
}

impl LockState {
    pub fn new(config: LockConfig, preview_mode: bool, preview_password: Option<&str>) -> Self {
        let colors = LockColors::from_config(&config);
        let springs = LockSprings::new(config.eyes.scale);
        let seed = (Local::now().timestamp_subsec_nanos() as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64)
            ^ 0xBA4C_4AB1;
        let preview_hint = if preview_mode {
            let pass = preview_password.unwrap_or("1234");
            format!("PREVIEW MODE  ·  pass: {pass}  ·  Esc clears  ·  Close window to exit")
        } else {
            String::new()
        };

        let mut state = Self {
            config,
            colors,
            phase: LockEyePhase::LockIn,
            springs,
            password: SecretBuffer::new(),
            caps_lock: false,
            preview_mode,
            preview_hint,
            clock_text: String::new(),
            date_text: String::new(),
            status_message: None,
            failed_attempts: 0,
            pointer_norm: (0.0, 0.0),
            elapsed_secs: 0.0,
            phase_elapsed: 0.0,
            locked_at: Instant::now(),
            last_typing_at: None,
            keystrokes_since_flip: 0,
            preferred_look_side: if (seed & 1) == 0 {
                LookSide::Left
            } else {
                LookSide::Right
            },
            blink_phase: None,
            next_blink_in: 3.4,
            shake_timer: 0.0,
            caught_startle_timer: 0.0,
            ready_to_unlock: false,
            next_wander_in: 4.5,
            dive_phase: None,
            rng_state: seed.max(1),
        };
        state.refresh_clock();
        state.apply_phase_targets();
        state
    }

    pub fn refresh_clock(&mut self) {
        let now = Local::now();
        self.clock_text = now.format(&self.config.clock.format).to_string();
        self.date_text = now.format(&self.config.date.format).to_string();
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x.max(1);
        x
    }

    /// True if `grace_seconds > 0` and we are still inside the unlock grace window.
    pub fn in_grace_period(&self) -> bool {
        let g = self.config.general.grace_seconds;
        g > 0 && self.locked_at.elapsed() < Duration::from_secs(u64::from(g))
    }

    /// Trigger immediate unlock (used when grace period fires).
    pub fn trigger_grace_unlock(&mut self) {
        self.enter_phase(LockEyePhase::UnlockSuccess);
    }

    /// Pointer movement in normalized `-1..=1` coordinates across the primary monitor.
    pub fn on_pointer_move(&mut self, norm_x: f32, norm_y: f32) {
        self.pointer_norm = (norm_x.clamp(-1.0, 1.0), norm_y.clamp(-1.0, 1.0));
        if matches!(self.phase, LockEyePhase::Idle) {
            // Very gentle, calm gaze follow so eyes feel alive while focused on the user
            self.springs.look_x.set_target(self.pointer_norm.0 * 0.28);
            self.springs.look_y.set_target(self.pointer_norm.1 * 0.16);
        }
    }

    /// Insert typed UTF-8 text (e.g. from `xkbcommon` `KeyEvent::utf8`).
    pub fn on_text_input(&mut self, text: &str) {
        if matches!(
            self.phase,
            LockEyePhase::Authenticating | LockEyePhase::UnlockSuccess
        ) {
            return;
        }
        // Filter out ASCII control chars (Enter, Backspace, Escape, Ctrl combos are handled separately)
        let filtered: String = text.chars().filter(|c| !c.is_control()).collect();
        if filtered.is_empty() {
            return;
        }

        let caught_peeking = matches!(self.phase, LockEyePhase::SneakyPeek { .. });
        self.password.push_str(&filtered);
        self.status_message = None;
        self.shake_timer = 0.0;
        self.last_typing_at = Some(Instant::now());
        self.keystrokes_since_flip += 1;

        let side = match self.phase {
            LockEyePhase::TypingLookAway { side } => {
                // Occasionally glance to the opposite upper corner on long passwords
                if self.keystrokes_since_flip >= 7 {
                    self.keystrokes_since_flip = 0;
                    side.opposite()
                } else {
                    side
                }
            }
            LockEyePhase::SneakyPeek { side } => {
                // Caught red-handed! Snap swiftly away to the opposite upper corner!
                self.keystrokes_since_flip = 0;
                self.caught_startle_timer = 0.28;
                self.springs.look_x.params.stiffness = 420.0;
                self.springs.look_y.params.stiffness = 420.0;
                side.opposite()
            }
            _ => {
                self.keystrokes_since_flip = 0;
                self.preferred_look_side = self.preferred_look_side.opposite();
                self.preferred_look_side
            }
        };

        if caught_peeking {
            // Crisp quick blink while snapping away guiltily
            self.blink_phase = Some(0.0);
        }
        self.enter_phase(LockEyePhase::TypingLookAway { side });
    }

    /// Delete one character (`Backspace`).
    pub fn on_backspace(&mut self) {
        if matches!(
            self.phase,
            LockEyePhase::Authenticating | LockEyePhase::UnlockSuccess
        ) {
            return;
        }
        if !self.password.pop_char() {
            return;
        }
        self.status_message = None;
        if self.password.is_empty() {
            self.last_typing_at = None;
            self.enter_phase(LockEyePhase::Idle);
        } else {
            self.last_typing_at = Some(Instant::now());
            // Playfully glance to the other upper corner when backspacing after several edits
            let side = match self.phase {
                LockEyePhase::TypingLookAway { side } | LockEyePhase::SneakyPeek { side } => {
                    self.keystrokes_since_flip += 1;
                    if self.keystrokes_since_flip >= 4 {
                        self.keystrokes_since_flip = 0;
                        side.opposite()
                    } else {
                        side
                    }
                }
                _ => self.preferred_look_side,
            };
            self.enter_phase(LockEyePhase::TypingLookAway { side });
        }
    }

    /// Delete the previous word (`Ctrl+W`).
    pub fn on_delete_word(&mut self) {
        if matches!(
            self.phase,
            LockEyePhase::Authenticating | LockEyePhase::UnlockSuccess
        ) {
            return;
        }
        if !self.password.delete_word() {
            return;
        }
        self.status_message = None;
        if self.password.is_empty() {
            self.last_typing_at = None;
            self.enter_phase(LockEyePhase::Idle);
        } else {
            self.last_typing_at = Some(Instant::now());
            let side = match self.phase {
                LockEyePhase::TypingLookAway { side } | LockEyePhase::SneakyPeek { side } => {
                    side.opposite()
                }
                _ => self.preferred_look_side,
            };
            self.enter_phase(LockEyePhase::TypingLookAway { side });
        }
    }

    /// Clear the entire password buffer (`Escape` / `Ctrl+U`) and smoothly return eyes to `Idle`.
    pub fn on_clear(&mut self) {
        if matches!(
            self.phase,
            LockEyePhase::Authenticating | LockEyePhase::UnlockSuccess
        ) {
            return;
        }
        self.password.clear_and_zeroize();
        self.last_typing_at = None;
        self.status_message = None;
        self.shake_timer = 0.0;
        self.enter_phase(LockEyePhase::Idle);
    }

    /// Submit password for authentication (`Enter`). Returns the cloned password bytes if
    /// authentication should start, or `None` if ignored (empty or already authenticating).
    pub fn on_submit(&mut self) -> Option<Vec<u8>> {
        if matches!(
            self.phase,
            LockEyePhase::Authenticating | LockEyePhase::UnlockSuccess
        ) {
            return None;
        }
        if self.password.is_empty() && self.config.general.ignore_empty_input {
            return None;
        }
        let secret = self.password.clone_bytes();
        self.last_typing_at = None;
        self.status_message = None;
        self.enter_phase(LockEyePhase::Authenticating);
        Some(secret)
    }

    /// Handle asynchronous PAM authentication result.
    pub fn on_auth_result(&mut self, success: bool) {
        if !matches!(self.phase, LockEyePhase::Authenticating) {
            return;
        }
        self.password.clear_and_zeroize();
        if success {
            self.status_message = None;
            self.enter_phase(LockEyePhase::UnlockSuccess);
        } else {
            self.failed_attempts = self.failed_attempts.saturating_add(1);
            self.status_message = Some(self.config.input_field.fail_text.clone());
            self.shake_timer = 0.48;
            self.enter_phase(LockEyePhase::WrongPassword);
        }
    }

    /// Transition to a new eye choreography phase and update all spring targets.
    pub fn enter_phase(&mut self, next: LockEyePhase) {
        if self.phase != next {
            self.phase = next;
            self.phase_elapsed = 0.0;
        }
        self.apply_phase_targets();
    }

    fn apply_phase_targets(&mut self) {
        // Restore default look stiffness unless we just snapped away from SneakyPeek
        if self.caught_startle_timer <= 0.0 {
            self.springs.look_x.params.stiffness = 240.0;
            self.springs.look_y.params.stiffness = 240.0;
        }
        let base_scale = self.config.eyes.scale;
        match self.phase {
            LockEyePhase::LockIn => {
                self.springs.eye_scale.set_target(base_scale);
                self.springs.eye_y_frac.set_target(0.285);
                self.springs.look_x.set_target(0.0);
                self.springs.look_y.set_target(0.0);
                self.springs.sleepy.set_target(0.0);
                self.springs.curious.set_target(0.12);
                self.springs.suspicious.set_target(0.0);
                self.springs.happy.set_target(0.0);
                self.springs.head_tilt.set_target(0.0);
                self.springs.pupil_scale.set_target(1.0);
                self.springs.ui_opacity.set_target(1.0);
                self.springs.error_flash.set_target(0.0);
                self.springs.input_focus.set_target(0.0);
            }
            LockEyePhase::Idle => {
                self.springs.eye_scale.set_target(base_scale);
                self.springs.eye_y_frac.set_target(0.285);
                self.springs.look_x.set_target(self.pointer_norm.0 * 0.28);
                self.springs.look_y.set_target(self.pointer_norm.1 * 0.16);
                self.springs.sleepy.set_target(0.0);
                self.springs.curious.set_target(0.0);
                self.springs.suspicious.set_target(0.0);
                self.springs.happy.set_target(0.0);
                self.springs.head_tilt.set_target(0.0);
                self.springs.pupil_scale.set_target(1.0);
                self.springs.ui_opacity.set_target(1.0);
                self.springs.error_flash.set_target(0.0);
                self.springs.input_focus.set_target(0.0);
            }
            LockEyePhase::TypingLookAway { side } => {
                let s = side.sign();
                self.springs.eye_scale.set_target(base_scale);
                self.springs.eye_y_frac.set_target(0.278);
                // Hard avert toward upper corner ("totally not looking, just admiring the ceiling")
                self.springs.look_x.set_target(s * 0.94);
                self.springs.look_y.set_target(-0.84);
                // Innocent half-lids + playful head tilt away from password box
                self.springs.sleepy.set_target(0.42);
                self.springs.curious.set_target(0.0);
                self.springs.suspicious.set_target(0.0);
                self.springs.happy.set_target(0.0);
                self.springs.head_tilt.set_target(s * 10.5);
                self.springs
                    .pupil_scale
                    .set_target(if self.caught_startle_timer > 0.0 {
                        0.82
                    } else {
                        0.96
                    });
                self.springs.ui_opacity.set_target(1.0);
                self.springs.error_flash.set_target(0.0);
                self.springs.input_focus.set_target(1.0);
            }
            LockEyePhase::SneakyPeek { side } => {
                let s = side.sign();
                self.springs.eye_scale.set_target(base_scale * 1.04);
                self.springs.eye_y_frac.set_target(0.300);
                // Head stays casually tilted away as if still ignoring you,
                // while pupils slyly dart down & back toward the password box!
                self.springs.look_x.set_target(-s * 0.42);
                self.springs.look_y.set_target(0.92);
                self.springs.sleepy.set_target(0.24);
                self.springs.curious.set_target(0.58);
                self.springs.suspicious.set_target(0.0);
                self.springs.happy.set_target(0.0);
                self.springs.head_tilt.set_target(s * 6.5);
                self.springs.pupil_scale.set_target(1.10);
                self.springs.ui_opacity.set_target(1.0);
                self.springs.error_flash.set_target(0.0);
                self.springs.input_focus.set_target(0.85);
            }
            LockEyePhase::Authenticating => {
                self.springs.eye_scale.set_target(base_scale * 1.02);
                self.springs.eye_y_frac.set_target(0.285);
                self.springs.look_x.set_target(0.0);
                self.springs.look_y.set_target(0.08);
                self.springs.sleepy.set_target(0.0);
                self.springs.curious.set_target(0.22);
                self.springs.suspicious.set_target(0.0);
                self.springs.happy.set_target(0.0);
                self.springs.head_tilt.set_target(0.0);
                self.springs.pupil_scale.set_target(0.95);
                self.springs.ui_opacity.set_target(1.0);
                self.springs.error_flash.set_target(0.0);
                self.springs.input_focus.set_target(1.0);
            }
            LockEyePhase::WrongPassword => {
                self.springs.eye_scale.set_target(base_scale * 0.97);
                self.springs.eye_y_frac.set_target(0.288);
                self.springs.look_x.set_target(0.0);
                self.springs.look_y.set_target(0.12);
                self.springs.sleepy.set_target(0.0);
                self.springs.curious.set_target(0.0);
                self.springs.suspicious.set_target(0.92);
                self.springs.happy.set_target(0.0);
                self.springs.head_tilt.set_target(-6.0);
                self.springs.pupil_scale.set_target(0.76);
                self.springs.ui_opacity.set_target(1.0);
                self.springs.error_flash.set_target(1.0);
                self.springs.input_focus.set_target(1.0);
            }
            LockEyePhase::UnlockSuccess => {
                // Happy crescent eyes first, then shrink smoothly back into the top-center notch!
                self.springs.eye_scale.set_target(1.25);
                self.springs.eye_y_frac.set_target(0.032);
                self.springs.look_x.set_target(0.0);
                self.springs.look_y.set_target(0.0);
                self.springs.sleepy.set_target(0.0);
                self.springs.curious.set_target(0.0);
                self.springs.suspicious.set_target(0.0);
                self.springs.happy.set_target(1.0);
                self.springs.head_tilt.set_target(0.0);
                self.springs.pupil_scale.set_target(1.0);
                self.springs.ui_opacity.set_target(0.0);
                self.springs.error_flash.set_target(0.0);
                self.springs.input_focus.set_target(0.0);
            }
        }
    }

    /// Advance choreography timers, blinks, sneaky-peek transitions, and springs by `dt` seconds.
    /// Returns `true` if another animation frame should be scheduled immediately.
    pub fn tick(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.001, 0.05);
        self.elapsed_secs += dt;
        self.phase_elapsed += dt;

        // Recover caught-peeking startle stiffness
        if self.caught_startle_timer > 0.0 {
            self.caught_startle_timer = (self.caught_startle_timer - dt).max(0.0);
            if self.caught_startle_timer == 0.0 {
                self.springs.look_x.params.stiffness = 240.0;
                self.springs.look_y.params.stiffness = 240.0;
                if matches!(self.phase, LockEyePhase::TypingLookAway { .. }) {
                    self.springs.pupil_scale.set_target(0.96);
                }
            }
        }

        // Decay horizontal wrong-password pill shake
        if self.shake_timer > 0.0 {
            self.shake_timer = (self.shake_timer - dt).max(0.0);
        }

        // Phase lifecycle transitions
        match self.phase {
            LockEyePhase::LockIn => {
                if self.phase_elapsed >= 0.48 && !self.springs.eye_scale.is_moving() {
                    self.enter_phase(LockEyePhase::Idle);
                }
            }
            LockEyePhase::TypingLookAway { side } => {
                if self.config.eyes.sneaky_peek && !self.password.is_empty() {
                    let delay = Duration::from_millis(self.config.eyes.sneaky_peek_delay_ms);
                    if self.last_typing_at.is_some_and(|t| t.elapsed() >= delay) {
                        self.enter_phase(LockEyePhase::SneakyPeek { side });
                    }
                }
            }
            LockEyePhase::WrongPassword => {
                if self.phase_elapsed >= 1.25 {
                    self.status_message = None;
                    self.enter_phase(LockEyePhase::Idle);
                }
            }
            LockEyePhase::UnlockSuccess => {
                // Keep happy crescent visible for the first 160ms, then glide cleanly into top notch
                if self.phase_elapsed < 0.16 {
                    self.springs
                        .eye_scale
                        .set_target(self.config.eyes.scale * 1.04);
                    self.springs.eye_y_frac.set_target(0.280);
                    self.springs.ui_opacity.set_target(0.85);
                } else {
                    self.springs.eye_scale.set_target(1.15);
                    self.springs.eye_y_frac.set_target(0.030);
                    self.springs.ui_opacity.set_target(0.0);
                }
                if self.phase_elapsed >= 0.56 {
                    self.ready_to_unlock = true;
                }
            }
            LockEyePhase::Idle | LockEyePhase::SneakyPeek { .. } | LockEyePhase::Authenticating => {
            }
        }

        // Idle wandering: every few seconds the crab scuttles to a new spot on the lock
        // stage (far trips = retract, slide, pop back up); any other phase recalls it home.
        if matches!(self.phase, LockEyePhase::Idle) {
            self.next_wander_in -= dt;
            if self.next_wander_in <= 0.0 {
                let r1 = (self.next_rand() % 1000) as f32 / 1000.0;
                let r2 = (self.next_rand() % 1000) as f32 / 1000.0;
                let r3 = (self.next_rand() % 1000) as f32 / 1000.0;
                let target_x = (r1 * 2.0 - 1.0) * 0.95;
                let target_y = (r2 * 2.0 - 1.0) * 0.8;
                if (target_x - self.springs.wander_x.current).abs() > 0.7 {
                    self.dive_phase = Some(0.0);
                }
                self.springs.wander_x.set_target(target_x);
                self.springs.wander_y.set_target(target_y);
                // Lead the trip with a glance in the travel direction
                let dir = (target_x - self.springs.wander_x.current).signum();
                self.springs.look_x.set_target(dir * 0.55);
                self.next_wander_in = 4.0 + r3 * 5.0;
            } else if !self.springs.wander_x.is_moving() && self.dive_phase.is_none() {
                // Settled: look back at the user (with gentle cursor follow)
                self.springs.look_x.set_target(self.pointer_norm.0 * 0.28);
            }
        } else {
            self.springs.wander_x.set_target(0.0);
            self.springs.wander_y.set_target(0.0);
            self.next_wander_in = 5.0;
        }
        if let Some(p) = self.dive_phase {
            let next = p + dt / 1.1;
            self.dive_phase = if next >= 1.0 { None } else { Some(next) };
        }

        // Organic irregular blinking (paused during happy crescent or suspicious squint)
        if !matches!(
            self.phase,
            LockEyePhase::WrongPassword | LockEyePhase::UnlockSuccess | LockEyePhase::LockIn
        ) {
            if let Some(p) = self.blink_phase.as_mut() {
                *p += dt / 0.175;
                if *p >= 1.0 {
                    self.blink_phase = None;
                }
            } else {
                self.next_blink_in -= dt;
                if self.next_blink_in <= 0.0 {
                    self.blink_phase = Some(0.0);
                    let r = (self.next_rand() % 3800) as f32 / 1000.0;
                    self.next_blink_in = 2.6 + r;
                }
            }
        } else {
            self.blink_phase = None;
        }

        let springs_moving = self.springs.step(dt);
        springs_moving || self.needs_continuous_animation()
    }

    /// Whether the lockscreen currently needs smooth vsync frames (breathing/pulse/timers/springs).
    pub fn needs_continuous_animation(&self) -> bool {
        self.springs.is_animating()
            || self.blink_phase.is_some()
            || self.shake_timer > 0.0
            || self.caught_startle_timer > 0.0
            || self.dive_phase.is_some()
            || matches!(
                self.phase,
                LockEyePhase::LockIn
                    | LockEyePhase::Authenticating
                    | LockEyePhase::WrongPassword
                    | LockEyePhase::UnlockSuccess
                    | LockEyePhase::Idle
                    | LockEyePhase::TypingLookAway { .. }
                    | LockEyePhase::SneakyPeek { .. }
            )
    }

    /// Current horizontal damped shake offset (logical px) for the password capsule.
    pub fn shake_offset_x(&self) -> f32 {
        if self.shake_timer <= 0.0 {
            return 0.0;
        }
        let progress = (self.shake_timer / 0.48).clamp(0.0, 1.0);
        let env = progress * progress;
        ((1.0 - progress) * std::f32::consts::TAU * 4.5).sin() * 14.0 * env
    }

    /// Current natural blink amount (`0.0` open .. `1.0` shut).
    pub fn current_blink(&self) -> f32 {
        match self.blink_phase {
            Some(p) => (p.clamp(0.0, 1.0) * std::f32::consts::PI).sin().powf(1.2),
            None => 0.0,
        }
    }

    /// Construct the live `EyePose` fed into the shared `crate::eyes::draw_crab_eyes` engine.
    pub fn to_eye_pose(&self) -> EyePose {
        // Gentle organic idle breathing (subtle ±1.4% scale wave over ~4.2s)
        let breath = 1.0 + (self.elapsed_secs * 1.48).sin() * 0.014;

        // Subtle focus pulse while PAM authentication is running
        let auth_pupil_mod = if matches!(self.phase, LockEyePhase::Authenticating) {
            1.0 + (self.phase_elapsed * 6.0).sin() * 0.11
        } else {
            1.0
        };

        // Tiny micro-drift in `SneakyPeek` so the peeking glance feels irresistibly alive
        let sneaky_drift_x = if matches!(self.phase, LockEyePhase::SneakyPeek { .. }) {
            (self.phase_elapsed * 1.9).sin() * 0.05
        } else {
            0.0
        };

        // While diving between spots the eyes retract fully into the "sand".
        let dive = self
            .dive_phase
            .map(|p| (p * std::f32::consts::PI).sin().powf(0.6))
            .unwrap_or(0.0);

        // Typing: crabs hide! Stalks shrink while pretending not to look.
        let shy = if matches!(self.phase, LockEyePhase::TypingLookAway { .. }) {
            0.78
        } else {
            1.0
        };

        EyePose {
            look_x: (self.springs.look_x.current + sneaky_drift_x).clamp(-1.0, 1.0),
            look_y: self.springs.look_y.current.clamp(-1.0, 1.0),
            blink: self.current_blink().max(dive),
            sleepy: self.springs.sleepy.current.clamp(0.0, 1.0),
            curious: self.springs.curious.current.clamp(0.0, 1.0),
            suspicious: self.springs.suspicious.current.clamp(0.0, 1.0),
            happy: self.springs.happy.current.clamp(0.0, 1.0),
            head_tilt_deg: self.springs.head_tilt.current,
            pupil_scale: (self.springs.pupil_scale.current * auth_pupil_mod).clamp(0.65, 1.3),
            breath_scale: breath,
            flip: 1.0,
            stalk_extend: shy,
            worried: 0.0,
            splay_deg: 0.0,
        }
    }

    pub fn eye_style(&self) -> EyeStyle {
        let e = self.colors.eye_color;
        EyeStyle {
            eye_color: e,
            pupil_color: self.colors.pupil_color,
            glint_color: tiny_skia::Color::WHITE,
            stalk_color: tiny_skia::Color::from_rgba(
                e.red() * 0.84,
                e.green() * 0.84,
                e.blue() * 0.86,
                e.alpha(),
            )
            .unwrap_or(e),
            socket_fill: None,
            socket_rim: tiny_skia::Color::from_rgba8(255, 255, 255, 26),
        }
    }

    /// Force a clean settled snapshot of a specific choreography phase (used for preview export & tests).
    pub fn snap_to_phase_for_preview(&mut self, phase: LockEyePhase, dots: usize) {
        self.password.clear_and_zeroize();
        for _ in 0..dots {
            self.password.push_str("a");
        }
        self.phase = phase;
        self.phase_elapsed = 0.25;
        self.blink_phase = None;
        self.shake_timer = if matches!(phase, LockEyePhase::WrongPassword) {
            0.34
        } else {
            0.0
        };
        self.status_message = if matches!(phase, LockEyePhase::WrongPassword) {
            Some(self.config.input_field.fail_text.clone())
        } else {
            None
        };
        self.apply_phase_targets();
        // Override unlock success to capture the joyful crescent blink before fading out
        if matches!(phase, LockEyePhase::UnlockSuccess) {
            self.springs
                .eye_scale
                .set_target(self.config.eyes.scale * 1.04);
            self.springs.eye_y_frac.set_target(0.285);
            self.springs.ui_opacity.set_target(0.92);
        }
        // Settle springs deterministically
        for _ in 0..160 {
            self.springs.step(1.0 / 60.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_buffer_handles_utf8_backspace_delete_word_and_zeroize() {
        let mut buf = SecretBuffer::new();
        buf.push_str("merhaba güneş");
        assert_eq!(buf.char_count(), 13);
        assert!(buf.pop_char()); // drops 'ş' (2-byte UTF-8)
        assert_eq!(buf.char_count(), 12);
        assert!(buf.delete_word()); // drops "güne"
        assert_eq!(buf.char_count(), 8); // "merhaba "
        buf.clear_and_zeroize();
        assert!(buf.is_empty());
        assert_eq!(buf.char_count(), 0);
        assert!(format!("{buf:?}").contains("REDACTED"));
    }

    #[test]
    fn full_lockscreen_eye_choreography_transitions() {
        let mut cfg = LockConfig::default();
        cfg.eyes.sneaky_peek_delay_ms = 2000;
        let mut st = LockState::new(cfg, true, Some("secret"));

        // Starts in LockIn and settles into Idle
        assert_eq!(st.phase, LockEyePhase::LockIn);
        for _ in 0..120 {
            st.tick(1.0 / 60.0);
        }
        assert_eq!(st.phase, LockEyePhase::Idle);

        // Ignoring empty submit when ignore_empty_input = true
        assert!(st.on_submit().is_none());
        assert_eq!(st.phase, LockEyePhase::Idle);

        // Typing immediately triggers TypingLookAway (averted gaze + innocent half-lids + head tilt)
        st.on_text_input("s");
        let first_side = match st.phase {
            LockEyePhase::TypingLookAway { side } => side,
            other => panic!("expected TypingLookAway, got {other:?}"),
        };
        for _ in 0..45 {
            st.tick(1.0 / 60.0);
        }
        let pose = st.to_eye_pose();
        assert!(pose.look_x.abs() > 0.7, "eyes should look hard to the side");
        assert!(pose.look_y < -0.5, "eyes should look up at the ceiling");
        assert!(pose.sleepy > 0.3, "upper lids should be innocently lowered");

        // Pausing beyond sneaky_peek_delay_ms triggers SneakyPeek!
        st.last_typing_at = Some(Instant::now() - Duration::from_millis(2300));
        st.tick(1.0 / 60.0);
        assert_eq!(st.phase, LockEyePhase::SneakyPeek { side: first_side });
        for _ in 0..45 {
            st.tick(1.0 / 60.0);
        }
        let peek_pose = st.to_eye_pose();
        assert!(
            peek_pose.look_y > 0.35,
            "sneaky peek should glance downward toward password"
        );

        // Pressing another key catches the eyes peeking and snaps to the opposite corner!
        st.on_text_input("e");
        assert_eq!(
            st.phase,
            LockEyePhase::TypingLookAway {
                side: first_side.opposite()
            }
        );
        assert!(st.caught_startle_timer > 0.0);

        // Submit -> Authenticating -> WrongPassword
        let payload = st.on_submit().expect("non-empty password should submit");
        assert_eq!(payload, b"se");
        assert_eq!(st.phase, LockEyePhase::Authenticating);

        st.on_auth_result(false);
        assert_eq!(st.phase, LockEyePhase::WrongPassword);
        assert!(
            st.password.is_empty(),
            "password must be wiped after auth attempt"
        );
        assert!(st.shake_timer > 0.0);
        assert!(st.status_message.is_some());

        // Settles back to Idle after ~1.25s
        for _ in 0..90 {
            st.tick(1.0 / 60.0);
        }
        assert_eq!(st.phase, LockEyePhase::Idle);

        // Submit -> Authenticating -> UnlockSuccess -> ready_to_unlock
        st.on_text_input("1234");
        let _ = st.on_submit().unwrap();
        st.on_auth_result(true);
        assert_eq!(st.phase, LockEyePhase::UnlockSuccess);
        for _ in 0..50 {
            st.tick(1.0 / 60.0);
        }
        assert!(st.ready_to_unlock);
    }

    #[test]
    fn clearing_password_returns_eyes_to_idle() {
        let mut st = LockState::new(LockConfig::default(), true, Some("1234"));
        st.enter_phase(LockEyePhase::Idle);
        st.on_text_input("a");
        assert!(matches!(st.phase, LockEyePhase::TypingLookAway { .. }));
        st.on_backspace();
        assert_eq!(st.phase, LockEyePhase::Idle);

        st.on_text_input("abc");
        assert!(matches!(st.phase, LockEyePhase::TypingLookAway { .. }));
        st.on_clear();
        assert_eq!(st.phase, LockEyePhase::Idle);
        assert!(st.password.is_empty());
    }
}
