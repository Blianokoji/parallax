//! Monitor description: orientation and aspect ratio labels.
use crate::desktop::{self, Rect};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Orientation {
    Landscape,
    Portrait,
    Square,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub id: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub primary: bool,
    pub orientation: Orientation,
    /// Human label, e.g. "16:9" or "9:16".
    pub ratio: String,
    /// Wallhaven `ratios` value, e.g. "16x9".
    pub ratio_query: String,
}

/// (label, wallhaven token, value w/h)
const RATIOS: &[(&str, &str, f64)] = &[
    ("32:9", "32x9", 32.0 / 9.0),
    ("21:9", "21x9", 21.0 / 9.0),
    ("16:9", "16x9", 16.0 / 9.0),
    ("16:10", "16x10", 16.0 / 10.0),
    ("3:2", "3x2", 3.0 / 2.0),
    ("4:3", "4x3", 4.0 / 3.0),
    ("5:4", "5x4", 5.0 / 4.0),
    ("1:1", "1x1", 1.0),
    ("10:16", "10x16", 10.0 / 16.0),
    ("9:16", "9x16", 9.0 / 16.0),
    ("9:18", "9x18", 9.0 / 18.0),
];

/// Nearest known ratio by log distance. Returns (label, wallhaven token).
pub fn nearest_ratio(width: u32, height: u32) -> (&'static str, &'static str) {
    let r = (width.max(1) as f64 / height.max(1) as f64).ln();
    RATIOS
        .iter()
        .min_by(|a, b| (a.2.ln() - r).abs().total_cmp(&(b.2.ln() - r).abs()))
        .map(|(l, q, _)| (*l, *q))
        .expect("RATIOS is non-empty")
}

pub fn orientation(width: u32, height: u32) -> Orientation {
    let r = width as f64 / height.max(1) as f64;
    if r > 1.05 {
        Orientation::Landscape
    } else if r < 0.95 {
        Orientation::Portrait
    } else {
        Orientation::Square
    }
}

#[allow(clippy::too_many_arguments)]
pub fn describe(index: usize, name: Option<&str>, x: i32, y: i32, width: u32, height: u32, scale: f64, primary: bool) -> Monitor {
    let (ratio, ratio_query) = nearest_ratio(width, height);
    let name = name.filter(|n| !n.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("Display {}", index + 1));
    Monitor {
        id: format!("{name}@{x},{y}"),
        name,
        x,
        y,
        width,
        height,
        scale,
        primary,
        orientation: orientation(width, height),
        ratio: ratio.into(),
        ratio_query: ratio_query.into(),
    }
}

pub fn list(app: &tauri::AppHandle) -> Result<Vec<Monitor>, String> {
    let primary = app.primary_monitor().map_err(|e| e.to_string())?;
    let monitors = app.available_monitors().map_err(|e| e.to_string())?;
    let mut list: Vec<Monitor> = monitors
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let p = m.position();
            let s = m.size();
            let is_primary = primary.as_ref().is_some_and(|pm| pm.position() == p && pm.size() == s);
            describe(i, m.name().map(String::as_str), p.x, p.y, s.width, s.height, m.scale_factor(), is_primary)
        })
        .collect();
    stabilize_ids(&mut list);
    let devices = desktop::monitor_device_paths();
    let rects: Vec<_> = devices.iter().map(|(_, rect)| *rect).collect();
    let mut used = BTreeSet::new();
    for monitor in &mut list {
        let rect = Rect { x: monitor.x, y: monitor.y, width: monitor.width, height: monitor.height };
        if let Some(index) = desktop::best_match(&rect, &rects) {
            let id = &devices[index].0;
            if used.insert(id) {
                monitor.id.clone_from(id);
            }
        }
    }
    Ok(list)
}

/// Prefer the OS display name as id so assignments survive rearranging
/// displays; keep the position suffix only when names collide.
pub fn stabilize_ids(list: &mut [Monitor]) {
    let names: Vec<String> = list.iter().map(|m| m.name.clone()).collect();
    for m in list.iter_mut() {
        if names.iter().filter(|n| **n == m.name).count() == 1 {
            m.id = m.name.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_screens() {
        assert_eq!(nearest_ratio(1920, 1080), ("16:9", "16x9"));
        assert_eq!(nearest_ratio(2560, 1600), ("16:10", "16x10"));
        assert_eq!(nearest_ratio(3440, 1440), ("21:9", "21x9"));
        assert_eq!(nearest_ratio(5120, 1440), ("32:9", "32x9"));
        assert_eq!(nearest_ratio(1080, 1920), ("9:16", "9x16"));
        assert_eq!(nearest_ratio(1200, 1920), ("10:16", "10x16"));
    }

    #[test]
    fn orientation_and_names() {
        let m = describe(1, None, -1080, 0, 1080, 1920, 1.0, false);
        assert_eq!(m.orientation, Orientation::Portrait);
        assert_eq!(m.name, "Display 2");
        assert_eq!(m.id, "Display 2@-1080,0");
        assert_eq!(orientation(1000, 1000), Orientation::Square);
    }

    #[test]
    fn ids_are_position_independent_unless_names_collide() {
        let mut l = vec![describe(0, Some("A"), 0, 0, 10, 10, 1.0, true), describe(1, Some("B"), 10, 0, 10, 10, 1.0, false), describe(2, Some("B"), 20, 0, 10, 10, 1.0, false)];
        stabilize_ids(&mut l);
        assert_eq!(l[0].id, "A");
        assert_eq!(l[1].id, "B@10,0");
    }
}
