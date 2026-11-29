//! Damped harmonic oscillator spring physics engine driving all motion in BarCrab.

use crate::config::{AnimationConfig, AnimationPreset};

/// Displacement threshold (in logical units / normalized space) below which a spring settles.
const POSITION_EPSILON: f32 = 0.005;
/// Velocity threshold below which a spring settles.
const VELOCITY_EPSILON: f32 = 0.005;
/// Maximum integration sub-step (240 Hz) to guarantee unconditional numerical stability.
const MAX_SUBSTEP_DT: f32 = 1.0 / 240.0;
/// Upper cap on frame delta time to prevent instability after long idle periods.
const MAX_FRAME_DT: f32 = 1.0 / 15.0;

/// Tunable spring stiffness and damping coefficients.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringParams {
    pub stiffness: f32,
    pub damping: f32,
}

impl SpringParams {
    pub const fn new(stiffness: f32, damping: f32) -> Self {
        Self { stiffness, damping }
    }

    /// Resolve spring parameters from the user's animation configuration.
    pub fn from_config(cfg: &AnimationConfig) -> Self {
        let base = match cfg.preset {
            AnimationPreset::Snappy => Self::new(420.0, 34.0),
            AnimationPreset::Smooth => Self::new(260.0, 30.0),
            AnimationPreset::Bouncy => Self::new(360.0, 22.0),
        };
        Self {
            stiffness: cfg.stiffness.unwrap_or(base.stiffness).clamp(40.0, 2000.0),
            damping: cfg.damping.unwrap_or(base.damping).clamp(4.0, 200.0),
        }
    }

    /// Slightly stiffer parameters suitable for small UI feedback (hover pills, sliders, opacity).
    pub fn brisk(self) -> Self {
        Self {
            stiffness: (self.stiffness * 1.35).min(2000.0),
            damping: (self.damping * 1.18).min(200.0),
        }
    }

    /// Critically-damped variant ideal for opacity cross-fades (never overshoots 0..1).
    pub fn crit_damped(self) -> Self {
        let k = (self.stiffness * 1.25).min(1800.0);
        let c = 2.0 * k.sqrt();
        Self {
            stiffness: k,
            damping: c,
        }
    }
}

/// Reusable 1D damped harmonic oscillator.
#[derive(Debug, Clone, Copy)]
pub struct Spring {
    pub current: f32,
    pub target: f32,
    pub velocity: f32,
    pub params: SpringParams,
    position_epsilon: f32,
    velocity_epsilon: f32,
}

impl Spring {
    /// Create a spring initialized at `initial` with zero velocity (already settled).
    pub fn new(initial: f32, params: SpringParams) -> Self {
        Self {
            current: initial,
            target: initial,
            velocity: 0.0,
            params,
            position_epsilon: POSITION_EPSILON,
            velocity_epsilon: VELOCITY_EPSILON,
        }
    }

    /// Create a normalized spring (0.0..=1.0) with tighter settlement thresholds.
    pub fn normalized(initial: f32, params: SpringParams) -> Self {
        Self {
            current: initial,
            target: initial,
            velocity: 0.0,
            params,
            position_epsilon: 0.0015,
            velocity_epsilon: 0.002,
        }
    }

    /// Update the target value without altering current position or momentum.
    #[inline]
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Immediately snap to `value` and zero out velocity.
    #[allow(dead_code)]
    #[inline]
    pub fn snap(&mut self, value: f32) {
        self.current = value;
        self.target = value;
        self.velocity = 0.0;
    }

    /// Add a tactile velocity impulse (e.g., on button press or notification arrival).
    #[inline]
    pub fn impulse(&mut self, delta_v: f32) {
        self.velocity += delta_v;
    }

    /// Update spring stiffness/damping dynamically (e.g., on live config hot-reload).
    #[inline]
    pub fn set_params(&mut self, params: SpringParams) {
        self.params = params;
    }

    /// Returns true when the spring is actively moving and requires another animation frame.
    #[inline]
    pub fn is_moving(&self) -> bool {
        (self.current - self.target).abs() > self.position_epsilon
            || self.velocity.abs() > self.velocity_epsilon
    }

    /// Advance the spring forward by `dt` seconds using sub-stepped semi-implicit Euler integration.
    ///
    /// Returns `true` if the spring is still in motion after advancing.
    pub fn advance(&mut self, dt: f32) -> bool {
        if !self.is_moving() {
            self.current = self.target;
            self.velocity = 0.0;
            return false;
        }

        let clamped_dt = dt.clamp(0.0, MAX_FRAME_DT);
        if clamped_dt <= 0.0 {
            return true;
        }

        let steps = (clamped_dt / MAX_SUBSTEP_DT).ceil().max(1.0) as u32;
        let h = clamped_dt / steps as f32;
        let k = self.params.stiffness;
        let c = self.params.damping;

        for _ in 0..steps {
            let displacement = self.current - self.target;
            let accel = -k * displacement - c * self.velocity;
            self.velocity += accel * h;
            self.current += self.velocity * h;
        }

        if !self.is_moving() {
            self.current = self.target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }

    /// Current value clamped to `[0.0, 1.0]` for opacity / progress uses.
    #[inline]
    pub fn unit_clamped(&self) -> f32 {
        self.current.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_converges_and_settles() {
        let mut s = Spring::new(200.0, SpringParams::new(420.0, 34.0));
        assert!(!s.is_moving());

        s.set_target(520.0);
        assert!(s.is_moving());

        let mut frames = 0;
        while s.advance(1.0 / 60.0) && frames < 600 {
            frames += 1;
        }

        assert!(
            frames < 180,
            "spring took too long to settle: {frames} frames"
        );
        assert!(!s.is_moving());
        assert_eq!(s.current, 520.0);
        assert_eq!(s.velocity, 0.0);
    }

    #[test]
    fn bouncy_preset_overshoots_smoothly() {
        let cfg = AnimationConfig {
            preset: AnimationPreset::Bouncy,
            stiffness: None,
            damping: None,
        };
        let mut s = Spring::new(0.0, SpringParams::from_config(&cfg));
        s.set_target(100.0);

        let mut max_val = 0.0_f32;
        for _ in 0..180 {
            s.advance(1.0 / 60.0);
            max_val = max_val.max(s.current);
        }

        assert!(
            max_val > 102.0,
            "bouncy spring should gently overshoot, got {max_val}"
        );
        assert!(!s.is_moving());
    }

    #[test]
    fn crit_damped_opacity_never_overshoots() {
        let params = SpringParams::new(360.0, 22.0).crit_damped();
        let mut s = Spring::normalized(0.0, params);
        s.set_target(1.0);

        for _ in 0..240 {
            s.advance(1.0 / 60.0);
            assert!(
                s.current <= 1.001,
                "critically damped overshot: {}",
                s.current
            );
            assert!(s.current >= -0.001);
        }
        assert!(!s.is_moving());
    }

    #[test]
    fn large_dt_is_stable() {
        let mut s = Spring::new(0.0, SpringParams::new(600.0, 30.0));
        s.set_target(300.0);
        s.advance(10.0); // simulate wake from long idle
        assert!(s.current.is_finite());
        assert!(s.velocity.is_finite());
        assert!(s.current >= 0.0 && s.current < 450.0);

        s.impulse(50.0);
        assert!(s.is_moving());
        s.snap(120.0);
        assert!(!s.is_moving());
        assert_eq!(s.current, 120.0);
    }
}
