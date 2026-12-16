//! OWNER: Sol. Stub until ticket 04 lands.
use super::Rect;
use std::path::Path;

pub fn set_static_wallpaper(_rect: Rect, _path: &Path) -> Result<(), String> {
    Err("not implemented".into())
}

pub fn pin_behind_icons(_window: &tauri::WebviewWindow, _rect: Rect) -> Result<(), String> {
    Err("not implemented".into())
}
