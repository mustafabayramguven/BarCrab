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

    /// Inform the backend which Wayland output connector BarCrab is currently anchored to
    /// (empty string = compositor default / focused monitor). Used for global eye tracking.
    fn set_target_output(&self, _output: &str) {}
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

/// Automatically detect the active Wayland compositor from environment variables and live sockets.
pub fn detect_backend(min_workspaces: u8, track_cursor: bool) -> Box<dyn CompositorBackend> {
    if let Some(backend) = niri::NiriBackend::detect() {
        info!("Detected Niri compositor via $NIRI_SOCKET");
        return Box::new(backend);
    }
    if let Some(backend) = hyprland::HyprlandBackend::detect(min_workspaces, track_cursor) {
        info!("Detected Hyprland compositor IPC socket");
        return Box::new(backend);
    }
    info!("No Niri/Hyprland IPC socket detected; running in generic zwlr_layer_shell_v1 mode");
    Box::new(GenericBackend)
}
