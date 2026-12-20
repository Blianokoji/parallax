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
    /// Overlapping area. Endpoints are widened to `i64` and area computed in `u64` so
    /// neither `x + width` nor `w * h` can overflow even for full `u32::MAX` spans.
    pub fn overlap(&self, o: &Rect) -> u64 {
        let w = (i64::from(self.x) + i64::from(self.width)).min(i64::from(o.x) + i64::from(o.width)) - i64::from(self.x).max(i64::from(o.x));
        let h = (i64::from(self.y) + i64::from(self.height)).min(i64::from(o.y) + i64::from(o.height)) - i64::from(self.y).max(i64::from(o.y));
        if w <= 0 || h <= 0 { 0 } else { (w as u64) * (h as u64) }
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

    #[test]
    fn overlap_does_not_overflow_at_the_edges_of_i32() {
        let far = Rect { x: i32::MAX - 10, y: i32::MIN, width: u32::MAX, height: u32::MAX };
        let near = Rect { x: i32::MAX - 20, y: -5, width: 100, height: 100 };
        // x: [MAX-10, MAX+80) is 90 wide; y: [-5, 95) is 100 tall. `x + width` would overflow i32.
        assert_eq!(far.overlap(&near), 90 * 100);
        let neg = Rect { x: i32::MIN, y: i32::MIN, width: 10, height: 10 };
        assert_eq!(neg.overlap(&Rect { x: i32::MIN + 5, y: i32::MIN + 5, width: 10, height: 10 }), 25);
        assert_eq!(neg.overlap(&Rect { x: 0, y: 0, width: 10, height: 10 }), 0);
        // Full-range two-axis overlap: u32::MAX^2 exceeds i64::MAX, so u64 is required.
        let full = Rect { x: i32::MIN, y: i32::MIN, width: u32::MAX, height: u32::MAX };
        assert_eq!(full.overlap(&full), u64::from(u32::MAX) * u64::from(u32::MAX));
    }
}
