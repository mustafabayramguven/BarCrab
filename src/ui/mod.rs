//! Slint-rendered Hub (`ui/hub.slint`): Concept "A + C".
//!
//! The Rust/tiny-skia engine keeps drawing what morphs out of the compact notch (the
//! obsidian shell and the crab eyes). Everything else in the Hub — cards, pages, the arms
//! with their slider pills and the legs with the page tabs — is a Slint component rendered
//! by Slint's CPU software renderer into a premultiplied RGBA layer that is composited
//! onto the bar canvas. Slint never sees Wayland: pointer events are forwarded to it, and
//! its callbacks come back as [`HubCommand`]s for the app to execute.

#[allow(clippy::all, clippy::pedantic, unused_qualifications, missing_docs)]
mod generated {
    slint::include_modules!();
}
mod host;

pub use generated::*;
pub use host::{HubCommand, HubHost, HubInputs, ANIM_PRESETS, SLIDESHOW_STEPS};

/// Animation preset for the Settings chip at `index`.
pub fn host_anim_preset(index: usize) -> Option<crate::config::AnimationPreset> {
    ANIM_PRESETS.get(index).copied()
}
