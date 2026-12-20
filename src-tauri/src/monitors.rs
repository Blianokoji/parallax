//! Monitor description: orientation and aspect ratio labels.
use crate::desktop::{self, Rect};
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpanAxis {
    Horizontal,
    Vertical,
}

/// Adjacent displays that can show one wallpaper across their union.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpanGroup {
    /// `span:<member ids, sorted, joined with "|">`: stable under enumeration order.
    pub id: String,
    /// Physical order: left to right, or top to bottom.
    pub monitor_ids: Vec<String>,
    /// Union bounding box in physical pixels.
    pub bounds: Rect,
    pub axis: SpanAxis,
    pub orientation: Orientation,
    /// e.g. "Display 1 + Display 2".
    pub label: String,
    pub ratio: String,
    /// Provider hint such as "32x9"; `None` when no familiar ratio is close.
    pub ratio_query: Option<String>,
}

/// Largest seam gap between neighbouring displays, in physical pixels.
const SPAN_MAX_GAP: i64 = 16;
/// Minimum shared edge, resolution match and group-wide alignment.
const SPAN_MIN_SHARE: f64 = 0.85;

pub fn rect_of(m: &Monitor) -> Rect {
    Rect { x: m.x, y: m.y, width: m.width, height: m.height }
}

/// Half-open edges as i64: (start, end) along `axis` and across it.
fn edges(r: &Rect, axis: SpanAxis) -> ((i64, i64), (i64, i64)) {
    let h = (i64::from(r.x), i64::from(r.x) + i64::from(r.width));
    let v = (i64::from(r.y), i64::from(r.y) + i64::from(r.height));
    match axis {
        SpanAxis::Horizontal => (h, v),
        SpanAxis::Vertical => (v, h),
    }
}

fn len((a, b): (i64, i64)) -> i64 {
    b - a
}

fn interiors_overlap(a: &Rect, b: &Rect) -> bool {
    let ((ax, ay), (bx, by)) = (edges(a, SpanAxis::Horizontal), edges(b, SpanAxis::Horizontal));
    ax.0.max(bx.0) < ax.1.min(bx.1) && ay.0.max(by.0) < ay.1.min(by.1)
}

/// `b` directly follows `a` along `axis` within the seam gap, sharing enough edge.
fn adjacent(a: &Rect, b: &Rect, axis: SpanAxis) -> bool {
    let ((a_main, a_cross), (b_main, b_cross)) = (edges(a, axis), edges(b, axis));
    let gap = b_main.0 - a_main.1;
    let shared = a_cross.1.min(b_cross.1) - a_cross.0.max(b_cross.0);
    (0..=SPAN_MAX_GAP).contains(&gap) && shared as f64 >= SPAN_MIN_SHARE * len(a_cross).min(len(b_cross)) as f64
}

/// Group-wide checks: similar cross-axis size and a common cross-axis band.
fn compatible(run: &[&Monitor], axis: SpanAxis) -> bool {
    let cross: Vec<_> = run.iter().map(|m| edges(&rect_of(m), axis).1).collect();
    let (min, max) = cross.iter().map(|&c| len(c)).fold((i64::MAX, 0), |(lo, hi), l| (lo.min(l), hi.max(l)));
    let common = cross.iter().map(|c| c.1).min().unwrap_or(0) - cross.iter().map(|c| c.0).max().unwrap_or(0);
    min as f64 >= SPAN_MIN_SHARE * max as f64 && common as f64 >= SPAN_MIN_SHARE * min as f64
}

fn union(rects: impl IntoIterator<Item = Rect>) -> Rect {
    let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
    for r in rects {
        let ((a, b), (c, d)) = edges(&r, SpanAxis::Horizontal);
        (x0, x1, y0, y1) = (x0.min(a), x1.max(b), y0.min(c), y1.max(d));
    }
    let clamp = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Rect { x: clamp(x0), y: clamp(y0), width: (x1 - x0).clamp(0, i64::from(u32::MAX)) as u32, height: (y1 - y0).clamp(0, i64::from(u32::MAX)) as u32 }
}

/// "Display 2" for `\\.\DISPLAY2`, else the OS name.
pub fn display_label(name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    let digits: String = upper.find("DISPLAY").map(|i| upper[i + 7..].chars().take_while(char::is_ascii_digit).collect()).unwrap_or_default();
    if digits.is_empty() { name.to_owned() } else { format!("Display {digits}") }
}

/// Familiar ultrawide labels (with reciprocals) within 4%, else the reduced ratio.
pub fn span_ratio(width: u32, height: u32) -> (String, Option<String>) {
    const FAMILIAR: &[(u32, u32)] = &[(21, 9), (32, 9), (48, 9), (9, 21), (9, 32), (9, 48)];
    let r = f64::from(width) / f64::from(height.max(1));
    if let Some((a, b)) = FAMILIAR.iter().find(|(a, b)| (r / (f64::from(*a) / f64::from(*b)) - 1.0).abs() <= 0.04) {
        return (format!("{a}:{b}"), Some(format!("{a}x{b}")));
    }
    let gcd = |mut a: u32, mut b: u32| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a.max(1)
    };
    let g = gcd(width, height);
    (format!("{}:{}", width / g, height / g), None)
}

/// Every compatible straight run of 2+ displays, sub-runs included, largest first.
pub fn detect_spans(monitors: &[Monitor]) -> Vec<SpanGroup> {
    let rects: Vec<Rect> = monitors.iter().map(rect_of).collect();
    // Square, empty, overlapping and mirrored displays never span.
    let eligible: Vec<usize> = (0..monitors.len())
        .filter(|&i| {
            let m = &monitors[i];
            m.width > 0 && m.height > 0 && m.orientation != Orientation::Square && !(0..monitors.len()).any(|j| j != i && interiors_overlap(&rects[i], &rects[j]))
        })
        .collect();
    let mut spans: Vec<SpanGroup> = Vec::new();
    for axis in [SpanAxis::Horizontal, SpanAxis::Vertical] {
        let mut stack: Vec<Vec<usize>> = eligible.iter().map(|&i| vec![i]).collect();
        while let Some(run) = stack.pop() {
            let last = *run.last().expect("runs are non-empty");
            for &next in &eligible {
                if run.contains(&next) || monitors[next].orientation != monitors[last].orientation || !adjacent(&rects[last], &rects[next], axis) {
                    continue;
                }
                let mut longer = run.clone();
                longer.push(next);
                let members: Vec<&Monitor> = longer.iter().map(|&i| &monitors[i]).collect();
                if !compatible(&members, axis) {
                    continue;
                }
                let bounds = union(longer.iter().map(|&i| rects[i]));
                let occluded = (0..monitors.len()).any(|j| !longer.contains(&j) && interiors_overlap(&bounds, &rects[j]));
                if !occluded {
                    spans.push(group(&members, bounds, axis));
                }
                stack.push(longer);
            }
        }
    }
    spans.sort_by(|a, b| b.monitor_ids.len().cmp(&a.monitor_ids.len()).then((a.bounds.x, a.bounds.y).cmp(&(b.bounds.x, b.bounds.y))).then(a.id.cmp(&b.id)));
    spans.dedup_by(|a, b| a.id == b.id);
    spans
}

fn group(members: &[&Monitor], bounds: Rect, axis: SpanAxis) -> SpanGroup {
    let mut sorted: Vec<&str> = members.iter().map(|m| m.id.as_str()).collect();
    sorted.sort_unstable();
    let (ratio, ratio_query) = span_ratio(bounds.width, bounds.height);
    SpanGroup {
        id: format!("span:{}", sorted.join("|")),
        monitor_ids: members.iter().map(|m| m.id.clone()).collect(),
        bounds,
        axis,
        orientation: members[0].orientation,
        label: members.iter().map(|m| display_label(&m.name)).collect::<Vec<_>>().join(" + "),
        ratio,
        ratio_query,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(name: &str, x: i32, y: i32, w: u32, h: u32) -> Monitor {
        Monitor { id: name.into(), ..describe(0, Some(&format!(r"\\.\{name}")), x, y, w, h, 1.0, false) }
    }

    fn ids(spans: &[SpanGroup]) -> Vec<Vec<&str>> {
        spans.iter().map(|s| s.monitor_ids.iter().map(String::as_str).collect()).collect()
    }

    #[test]
    fn two_landscape_plus_portrait_spans_only_the_landscapes() {
        let ms = [mon("DISPLAY1", 0, 0, 1920, 1080), mon("DISPLAY2", 1920, 0, 1920, 1080), mon("DISPLAY3", 3840, -420, 1080, 1920)];
        let spans = detect_spans(&ms);
        assert_eq!(ids(&spans), [["DISPLAY1", "DISPLAY2"]]);
        let s = &spans[0];
        assert_eq!(s.id, "span:DISPLAY1|DISPLAY2");
        assert_eq!(s.bounds, Rect { x: 0, y: 0, width: 3840, height: 1080 });
        assert_eq!((s.axis, s.orientation), (SpanAxis::Horizontal, Orientation::Landscape));
        assert_eq!(s.label, "Display 1 + Display 2");
        assert_eq!((s.ratio.as_str(), s.ratio_query.as_deref()), ("32:9", Some("32x9")));
    }

    #[test]
    fn negative_origin_dual_1080p_windows_device_ids_detect_span() {
        let mut d5 = describe(0, Some(r"\\.\DISPLAY5"), 0, 0, 1920, 1080, 1.0, true);
        d5.id = r"\\?\DISPLAY#GSM5C89#5&2518f9bb&0&UID4354#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into();
        let mut d6 = describe(1, Some(r"\\.\DISPLAY6"), -1920, 0, 1920, 1080, 1.0, false);
        d6.id = r"\\?\DISPLAY#GSM5C89#5&2518f9bb&0&UID4356#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}".into();
        let spans = detect_spans(&[d5, d6]);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].label, "Display 6 + Display 5");
        assert_eq!(spans[0].bounds, Rect { x: -1920, y: 0, width: 3840, height: 1080 });
        assert_eq!((spans[0].ratio.as_str(), spans[0].ratio_query.as_deref()), ("32:9", Some("32x9")));
    }

    #[test]
    fn three_aligned_screens_offer_triple_and_both_pairs() {
        let ms = [mon("DISPLAY3", 3840, 0, 1920, 1080), mon("DISPLAY1", 0, 0, 1920, 1080), mon("DISPLAY2", 1920, 0, 1920, 1080)];
        let spans = detect_spans(&ms);
        assert_eq!(ids(&spans), vec![vec!["DISPLAY1", "DISPLAY2", "DISPLAY3"], vec!["DISPLAY1", "DISPLAY2"], vec!["DISPLAY2", "DISPLAY3"]]);
        assert_eq!((spans[0].ratio.as_str(), spans[0].ratio_query.as_deref()), ("48:9", Some("48x9")));
    }

    #[test]
    fn mixed_heights_with_negative_origin() {
        let ms = [mon("DISPLAY1", -1920, -60, 1920, 1200), mon("DISPLAY2", 0, 0, 1920, 1080)];
        let spans = detect_spans(&ms);
        assert_eq!(ids(&spans), [["DISPLAY1", "DISPLAY2"]]);
        assert_eq!(spans[0].bounds, Rect { x: -1920, y: -60, width: 3840, height: 1200 });
        assert_eq!((spans[0].ratio.as_str(), spans[0].ratio_query.as_deref()), ("16:5", None));
        // Scale never matters.
        let mut scaled = ms.clone();
        scaled[0].scale = 1.5;
        assert_eq!(detect_spans(&scaled), spans);
        // Resolution ratio 1080/1440 = 0.75 < 0.85.
        assert!(detect_spans(&[mon("A", 0, 0, 2560, 1440), mon("B", 2560, 0, 1920, 1080)]).is_empty());
    }

    #[test]
    fn vertical_stack() {
        let ms = [mon("DISPLAY2", 0, 1080, 1920, 1080), mon("DISPLAY1", 0, 0, 1920, 1080)];
        let spans = detect_spans(&ms);
        assert_eq!(ids(&spans), [["DISPLAY1", "DISPLAY2"]]);
        assert_eq!(spans[0].axis, SpanAxis::Vertical);
        assert_eq!(spans[0].ratio, "8:9");
    }

    #[test]
    fn seam_gap_limit_is_inclusive_at_16px() {
        assert_eq!(detect_spans(&[mon("A", 0, 0, 1920, 1080), mon("B", 1936, 0, 1920, 1080)]).len(), 1);
        assert!(detect_spans(&[mon("A", 0, 0, 1920, 1080), mon("B", 1937, 0, 1920, 1080)]).is_empty());
    }

    #[test]
    fn rejects_diagonal_overlapping_mirrored_square_and_misaligned() {
        let a = mon("A", 0, 0, 1920, 1080);
        // Diagonal: shared edge only 50% of height.
        assert!(detect_spans(&[a.clone(), mon("B", 1920, 540, 1920, 1080)]).is_empty());
        // Overlapping and mirrored.
        assert!(detect_spans(&[a.clone(), mon("B", 1900, 0, 1920, 1080)]).is_empty());
        assert!(detect_spans(&[a.clone(), mon("B", 0, 0, 1920, 1080), mon("C", 1920, 0, 1920, 1080)]).is_empty());
        // Square.
        assert!(detect_spans(&[mon("A", 0, 0, 1080, 1080), mon("B", 1080, 0, 1080, 1080)]).is_empty());
        // Pairs align at 90%, but the 3-chain drifts: common band 864 < 0.85 * 1080.
        let drift = [a, mon("B", 1920, 108, 1920, 1080), mon("C", 3840, 216, 1920, 1080)];
        assert_eq!(ids(&detect_spans(&drift)), [["A", "B"], ["B", "C"]]);
    }

    #[test]
    fn rejects_candidate_occluding_a_non_member() {
        // C (portrait) sits inside the union's bounding box between the tall A and B rows.
        let ms = [mon("A", 0, 0, 1920, 1200), mon("B", 1920, 120, 1920, 1080), mon("C", 1920, 0, 100, 100)];
        assert!(detect_spans(&ms).is_empty());
    }

    #[test]
    fn ids_are_stable_under_shuffled_enumeration() {
        let ms = [mon("DISPLAY1", 0, 0, 1920, 1080), mon("DISPLAY2", 1920, 0, 1920, 1080), mon("DISPLAY3", 3840, 0, 1920, 1080)];
        let base = detect_spans(&ms);
        for order in [[2, 0, 1], [1, 2, 0], [2, 1, 0]] {
            let shuffled: Vec<_> = order.iter().map(|&i| ms[i].clone()).collect();
            assert_eq!(detect_spans(&shuffled), base);
        }
    }

    #[test]
    fn span_ratio_labels() {
        assert_eq!(span_ratio(3440, 1440), ("21:9".into(), Some("21x9".into())));
        assert_eq!(span_ratio(1080, 3840), ("9:32".into(), Some("9x32".into())));
        assert_eq!(span_ratio(2160, 1920), ("9:8".into(), None));
        assert_eq!(display_label(r"\\.\DISPLAY12"), "Display 12");
        assert_eq!(display_label("Dell U2720Q"), "Dell U2720Q");
    }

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
