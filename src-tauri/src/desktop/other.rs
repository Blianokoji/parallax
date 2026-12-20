//! Non-Windows fallback (v0.1): live windows stay as normal borderless windows.
use super::Rect;
use std::path::{Path, PathBuf};

pub fn monitor_device_paths() -> Vec<(String, Rect)> {
    Vec::new()
}

pub fn set_static_wallpaper(_rect: Rect, _path: &Path) -> Result<(), String> {
    Err("Per-monitor static wallpapers aren't supported on this OS yet.".into())
}

pub fn set_tiles(_tiles: &[(Rect, PathBuf)]) -> Result<(), String> {
    Err("Spanned static wallpapers aren't supported on this OS yet.".into())
}

pub fn current_wallpapers() -> Vec<(Rect, String)> {
    Vec::new()
}

pub fn pin_behind_icons(_window: &tauri::WebviewWindow, _rect: Rect) -> Result<(), String> {
    Ok(())
}

pub fn is_pinned_valid(_window: &tauri::WebviewWindow) -> bool {
    true
}

pub fn desktop_ready() -> bool {
    false
}
