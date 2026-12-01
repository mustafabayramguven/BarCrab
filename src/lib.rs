//! BarCrab library crate — shared modules for both the `barcrab` Dynamic Notch status bar
//! and the `barcrab-lock` Wayland lockscreen (zero eye-engine or physics duplication).

pub mod app;
pub mod audio;
pub mod brightness;
pub mod cli;
pub mod clipboard;
pub mod compositor;
pub mod config;
pub mod dbus;
pub mod event;
pub mod eyes;
pub mod imaging;
pub mod ipc;
pub mod launcher;
pub mod lock;
pub mod network;
pub mod physics;
pub mod render;
pub mod state;
pub mod telemetry;
pub mod traymenu;
pub mod ui;
pub mod wallengine;
pub mod wallpaper;
