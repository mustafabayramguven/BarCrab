//! Direct Wayland wallpaper discovery & non-blocking wallpaper switcher.
//!
//! Automatically detects `swww`, `awww`, `hyprpaper`, or `swaybg`, or runs a user-configured
//! `wallpaper.command` template (`{path}` placeholder). Also supports native file dialogs
//! (`zenity` / `kdialog`) off-thread when the user clicks "Browse".

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use calloop::channel::Sender;
use tracing::{info, warn};

use crate::event::AppEvent;

/// Tracks any spawned `swaybg` child so switching wallpapers replaces it cleanly without orphans.
#[derive(Clone, Default)]
pub struct WallpaperManager {
    swaybg_child: Arc<Mutex<Option<Child>>>,
}

impl WallpaperManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scan `configured_dir` (expanding `~`) for image files on a background thread.
    pub fn scan_directory(&self, configured_dir: String, tx: Sender<AppEvent>) {
        let _ = thread::Builder::new()
            .name("barcrab-wall-scan".into())
            .spawn(move || {
                let (resolved_dir, files) = discover_wallpapers(&configured_dir);
                let _ = tx.send(AppEvent::WallpapersLoaded {
                    directory: resolved_dir.to_string_lossy().to_string(),
                    files,
                });
            });
    }

    /// Apply `path` as the active Wayland wallpaper without blocking the UI thread.
    pub fn apply(&self, path: PathBuf, custom_cmd: String, tx: Sender<AppEvent>) {
        let swaybg_slot = Arc::clone(&self.swaybg_child);
        let _ = thread::Builder::new()
            .name("barcrab-wall-set".into())
            .spawn(move || {
                let result = apply_wallpaper_sync(&path, &custom_cmd, &swaybg_slot);
                match result {
                    Ok(backend) => {
                        info!("Applied wallpaper {} via {backend}", path.display());
                        let _ = tx.send(AppEvent::WallpaperApplied {
                            path: path.to_string_lossy().to_string(),
                            status: format!("Applied ({backend})"),
                        });
                    }
                    Err(err) => {
                        warn!("Wallpaper apply failed: {err}");
                        let _ = tx.send(AppEvent::WallpaperApplied {
                            path: path.to_string_lossy().to_string(),
                            status: err,
                        });
                    }
                }
            });
    }

    /// Launch a native file picker (`zenity` or `kdialog`) asynchronously to select any image.
    pub fn pick_file_dialog(&self, start_dir: String, tx: Sender<AppEvent>) {
        let mgr = self.clone();
        let _ = thread::Builder::new()
            .name("barcrab-wall-pick".into())
            .spawn(move || {
                let dir = expand_tilde(&start_dir);
                if let Some(chosen) = run_file_picker(&dir) {
                    if let Some(parent) = chosen.parent() {
                        mgr.scan_directory(parent.to_string_lossy().to_string(), tx.clone());
                    }
                    let _ = tx.send(AppEvent::WallpaperPicked {
                        path: chosen.to_string_lossy().to_string(),
                    });
                }
            });
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home".into());
        return PathBuf::from(home).join(rest);
    }
    if trimmed == "~" {
        return PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/home".into()));
    }
    PathBuf::from(trimmed)
}

/// Discover supported wallpaper images inside `configured_dir` (with smart fallbacks).
pub fn discover_wallpapers(configured_dir: &str) -> (PathBuf, Vec<PathBuf>) {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/home".into()));
    let mut candidates = Vec::new();
    if !configured_dir.trim().is_empty() {
        candidates.push(expand_tilde(configured_dir));
    }
    candidates.push(home.join("Pictures").join("Wallpapers"));
    candidates.push(home.join("Pictures").join("wallpapers"));
    candidates.push(home.join("Wallpapers"));
    candidates.push(home.join("Pictures"));

    for dir in candidates {
        if dir.is_dir() {
            let files = collect_images(&dir);
            if !files.is_empty() {
                return (dir, files);
            }
        }
    }

    let fallback = if configured_dir.trim().is_empty() {
        home.join("Pictures").join("Wallpapers")
    } else {
        expand_tilde(configured_dir)
    };
    (fallback, Vec::new())
}

fn collect_images(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut images: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_image_path(p))
        .collect();
    images.sort();
    images.truncate(64);
    images
}

pub fn is_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "avif" | "jxl"
    )
}

fn apply_wallpaper_sync(
    path: &Path,
    custom_cmd: &str,
    swaybg_slot: &Arc<Mutex<Option<Child>>>,
) -> Result<&'static str, String> {
    let path_str = path.to_string_lossy().to_string();

    // 1. User-defined custom command template (e.g. `swww img {path}`)
    if !custom_cmd.trim().is_empty() {
        let escaped = shell_single_quote(&path_str);
        let cmdline = if custom_cmd.contains("{path}") {
            custom_cmd.replace("{path}", &escaped)
        } else {
            format!("{custom_cmd} {escaped}")
        };
        let status = Command::new("sh")
            .args(["-c", &cmdline])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("custom cmd error: {e}"))?;
        return if status.success() {
            Ok("custom")
        } else {
            Err("Custom wallpaper command failed".into())
        };
    }

    // 2. swww (popular on Niri & Hyprland)
    if try_swww_like("swww", &path_str) {
        return Ok("swww");
    }

    // 3. awww (community fork of swww on Arch/CachyOS)
    if try_swww_like("awww", &path_str) {
        return Ok("awww");
    }

    // 4. hyprpaper via hyprctl
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && try_hyprpaper(&path_str) {
        return Ok("hyprpaper");
    }

    // 5. swaybg fallback (replace previous BarCrab-owned swaybg cleanly)
    if let Ok(child) = Command::new("swaybg")
        .args(["-i", &path_str, "-m", "fill"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Ok(mut guard) = swaybg_slot.lock() {
            if let Some(mut old) = guard.take() {
                let _ = old.kill();
                let _ = old.wait();
            }
            *guard = Some(child);
        }
        return Ok("swaybg");
    }

    Err("Install swww, hyprpaper, or swaybg".into())
}

fn try_swww_like(bin: &str, path: &str) -> bool {
    Command::new(bin)
        .args([
            "img",
            path,
            "--transition-type",
            "grow",
            "--transition-duration",
            "0.6",
            "--transition-fps",
            "60",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn try_hyprpaper(path: &str) -> bool {
    let preload = Command::new("hyprctl")
        .args(["hyprpaper", "preload", path])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !preload.is_ok_and(|s| s.success()) {
        return false;
    }
    Command::new("hyprctl")
        .args(["hyprpaper", "wallpaper", &format!(",{path}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_file_picker(start_dir: &Path) -> Option<PathBuf> {
    let start_arg = format!("{}/", start_dir.display());
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--title=Select Wallpaper",
            "--filename",
            &start_arg,
            "--file-filter=Images | *.png *.jpg *.jpeg *.webp *.bmp *.avif",
        ])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getopenfilename",
            &start_arg,
            "*.png *.jpg *.jpeg *.webp|Image Files",
        ])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    None
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_wallpaper_image_extensions() {
        assert!(is_image_path(Path::new("/wall/nord.png")));
        assert!(is_image_path(Path::new("/wall/tokyo.WEBP")));
        assert!(!is_image_path(Path::new("/wall/notes.txt")));
    }
}
