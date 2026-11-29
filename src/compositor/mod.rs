//! Auto-detecting Wayland compositor integration (Niri, Hyprland, and generic fallback).

pub mod hyprland;
pub mod niri;

use calloop::channel::Sender;
use tracing::info;

use crate::event::AppEvent;

/// Trait implemented by reactive compositor backends.
pub trait CompositorBackend: Send + Sync {
    /// Human-readable backend name (`"niri"`, `"hyprland"`, `"generic"`).
    fn name(&self) -> &'static str;

    /// Start streaming compositor events into `tx` on a lightweight blocking reader thread.
    fn start(&self, tx: Sender<AppEvent>);

    /// Request the compositor to focus workspace `id`.
    fn focus_workspace(&self, id: i64);
}

/// Generic no-op fallback for any `zwlr_layer_shell_v1` compositor without dedicated IPC.
pub struct GenericBackend;

impl CompositorBackend for GenericBackend {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn start(&self, _tx: Sender<AppEvent>) {}

    fn focus_workspace(&self, _id: i64) {}
}

/// Automatically detect the active Wayland compositor from standard environment variables.
pub fn detect_backend() -> Box<dyn CompositorBackend> {
    if let Some(backend) = niri::NiriBackend::detect() {
        info!("Detected Niri compositor via $NIRI_SOCKET");
        return Box::new(backend);
    }
    if let Some(backend) = hyprland::HyprlandBackend::detect() {
        info!("Detected Hyprland compositor via $HYPRLAND_INSTANCE_SIGNATURE");
        return Box::new(backend);
    }
    info!("No Niri/Hyprland IPC socket detected; running in generic zwlr_layer_shell_v1 mode");
    Box::new(GenericBackend)
}
