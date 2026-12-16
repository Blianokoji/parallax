//! OS desktop integration. OWNER: Sol. Contract: vault/Spec.md#Seams.
use std::path::Path;

/// Rectangle in physical pixels, virtual-screen coordinates (may be negative).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as imp;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
use self::other as imp;

/// Set a persistent static wallpaper on the monitor whose bounds equal `rect`.
pub fn set_static_wallpaper(rect: Rect, path: &Path) -> Result<(), String> {
    imp::set_static_wallpaper(rect, path)
}

/// Re-parent `window` behind the desktop icons, covering `rect`.
pub fn pin_behind_icons(window: &tauri::WebviewWindow, rect: Rect) -> Result<(), String> {
    imp::pin_behind_icons(window, rect)
}
