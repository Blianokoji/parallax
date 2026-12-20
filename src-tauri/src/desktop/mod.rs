//! OS desktop integration. Contract: vault/Spec.md#Seams.
use std::path::{Path, PathBuf};

/// Rectangle in physical pixels, virtual-screen coordinates (may be negative).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn overlap(&self, o: &Rect) -> i64 {
        let w = (self.x + self.width as i32).min(o.x + o.width as i32) - self.x.max(o.x);
        let h = (self.y + self.height as i32).min(o.y + o.height as i32) - self.y.max(o.y);
        if w <= 0 || h <= 0 { 0 } else { w as i64 * h as i64 }
    }
}

/// Index of the candidate equal to `target`, else the one with the largest overlap.
pub fn best_match(target: &Rect, candidates: &[Rect]) -> Option<usize> {
    candidates.iter().position(|c| c == target).or_else(|| {
        candidates.iter().enumerate().map(|(i, c)| (i, target.overlap(c))).filter(|(_, o)| *o > 0).max_by_key(|(_, o)| *o).map(|(i, _)| i)
    })
}

pub mod occlusion;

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

/// Set one tile per monitor (matched by rect) in one pass, keeping the system-wide Fill
/// position. If any monitor fails, the ones already changed get their prior wallpaper back.
pub fn set_tiles(tiles: &[(Rect, PathBuf)]) -> Result<(), String> {
    imp::set_tiles(tiles)
}

/// Every monitor's current wallpaper path as the OS reports it.
pub fn current_wallpapers() -> Vec<(Rect, String)> {
    imp::current_wallpapers()
}

/// Re-parent `window` behind the desktop icons, covering `rect`. Call on the main thread.
pub fn pin_behind_icons(window: &tauri::WebviewWindow, rect: Rect) -> Result<(), String> {
    imp::pin_behind_icons(window, rect)
}

pub use imp::{is_pinned_valid, monitor_device_paths};

/// Whether a desktop layer to host live wallpapers was found.
pub fn desktop_ready() -> bool {
    imp::desktop_ready()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_then_overlap() {
        let a = Rect { x: 0, y: 0, width: 1920, height: 1080 };
        let b = Rect { x: -1080, y: -300, width: 1080, height: 1920 };
        assert_eq!(best_match(&b, &[a, b]), Some(1));
        let shifted = Rect { x: -1070, y: -300, width: 1080, height: 1920 };
        assert_eq!(best_match(&shifted, &[a, b]), Some(1));
        assert_eq!(best_match(&Rect { x: 9000, y: 0, width: 10, height: 10 }, &[a, b]), None);
    }
}
