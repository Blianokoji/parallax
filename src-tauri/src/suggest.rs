//! Fit score: how well an image of (iw, ih) fills a screen of (sw, sh).
use crate::library::Item;

/// 0.0..=1.0. Product of the fraction kept by a cover-crop and a mild
/// resolution factor (upscaling is penalised, never below 0.6x).
pub fn score(iw: u32, ih: u32, sw: u32, sh: u32) -> f32 {
    if iw == 0 || ih == 0 || sw == 0 || sh == 0 {
        return 0.0;
    }
    let ai = iw as f64 / ih as f64;
    let as_ = sw as f64 / sh as f64;
    let kept = (ai / as_).min(as_ / ai);
    // Pixels available after cropping vs pixels needed.
    let crop_px = iw as f64 * ih as f64 * kept;
    let res = (crop_px / (sw as f64 * sh as f64)).min(1.0).sqrt();
    (kept * (0.6 + 0.4 * res)) as f32
}

/// Fraction of the image a cover-crop keeps on a screen of (sw, sh).
fn kept(iw: u32, ih: u32, sw: u32, sh: u32) -> f64 {
    let (ai, as_) = (f64::from(iw) / f64::from(ih), f64::from(sw) / f64::from(sh));
    (ai / as_).min(as_ / ai)
}

/// Match ratio: the crop keeps >= 90% and the image covers >= 80% of each target edge.
pub fn matches_ratio(iw: u32, ih: u32, sw: u32, sh: u32) -> bool {
    kept(iw, ih, sw, sh) >= 0.90 && (f64::from(iw) / f64::from(sw)).min(f64::from(ih) / f64::from(sh)) >= 0.80
}

/// A cover-crop needs at most 1.25x upscaling, whatever the ratio.
fn crisp_cover(iw: u32, ih: u32, sw: u32, sh: u32) -> bool {
    (f64::from(sw) / f64::from(iw)).max(f64::from(sh) / f64::from(ih)) <= 1.25
}

/// Fewer ratio matches than this on a page widens it with crisp cover-crop candidates.
const SPARSE: usize = 6;

/// Filters a provider page for a (sw, sh) target and ranks it: ratio matches first, then
/// widened cover-crop candidates, then items of unknown size; within each tier
/// native-or-larger before upscaled, then by kept fraction, then provider order.
/// With `filter` off nothing is dropped. Sets each item's `score`.
pub fn rank(items: Vec<Item>, sw: u32, sh: u32, filter: bool) -> Vec<Item> {
    if sw == 0 || sh == 0 {
        return items;
    }
    let known = |i: &Item| i.width > 0 && i.height > 0;
    let strict = items.iter().filter(|i| known(i) && matches_ratio(i.width, i.height, sw, sh)).count();
    let mut ranked: Vec<(u8, bool, f64, usize, Item)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(order, mut item)| {
            if !known(&item) {
                item.score = None;
                return Some((2, false, 0.0, order, item));
            }
            let (iw, ih) = (item.width, item.height);
            let tier = if matches_ratio(iw, ih, sw, sh) {
                0
            } else if !filter || (strict < SPARSE && crisp_cover(iw, ih, sw, sh)) {
                1
            } else {
                return None;
            };
            item.score = Some(score(iw, ih, sw, sh));
            Some((tier, iw >= sw && ih >= sh, kept(iw, ih, sw, sh), order, item))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(b.2.total_cmp(&a.2)).then(a.3.cmp(&b.3)));
    ranked.into_iter().map(|r| r.4).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Kind;

    fn img(w: u32, h: u32) -> Item {
        Item { id: format!("{w}x{h}"), kind: Kind::Image, title: String::new(), thumb: String::new(), src: String::new(), width: w, height: h, origin: "wikimedia".into(), score: None }
    }

    fn order(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn ultrawide_ranks_native_first_and_keeps_smaller_matches() {
        let page: Vec<_> = [(3200, 900), (1920, 1080), (3840, 1080), (5120, 1440), (3440, 1440), (7680, 2160), (3840, 1080), (2560, 720), (3100, 872)].into_iter().map(|(w, h)| img(w, h)).collect();
        let ranked = rank(page, 3840, 1080, true);
        // 6 ratio matches: no widening, so 16:9 and 21:9 are excluded; 2560x720 covers < 80%.
        assert_eq!(order(&ranked), ["3840x1080", "5120x1440", "7680x2160", "3840x1080", "3200x900", "3100x872"]);
        assert!(ranked.iter().all(|i| i.score.is_some()));
    }

    #[test]
    fn sparse_pages_widen_with_crisp_cover_candidates_below_matches() {
        let page = vec![img(1920, 1080), img(3840, 2160), img(3200, 900), img(3440, 1440)];
        assert_eq!(order(&rank(page.clone(), 3840, 1080, true)), ["3200x900", "3840x2160", "3440x1440"]);
        // Match ratio off: nothing dropped, matches still first.
        assert_eq!(order(&rank(page, 3840, 1080, false)), ["3200x900", "3840x2160", "3440x1440", "1920x1080"]);
    }

    #[test]
    fn unknown_dimensions_stay_last_without_score() {
        let ranked = rank(vec![img(0, 0), img(1920, 1080)], 1920, 1080, true);
        assert_eq!(order(&ranked), ["1920x1080", "0x0"]);
        assert_eq!(ranked[1].score, None);
    }

    #[test]
    fn match_ratio_thresholds() {
        assert!(matches_ratio(3200, 900, 3840, 1080));
        assert!(matches_ratio(3100, 872, 3840, 1080));
        assert!(!matches_ratio(3000, 840, 3840, 1080));
        assert!(!matches_ratio(2560, 720, 3840, 1080));
        assert!(!matches_ratio(3840, 2160, 3840, 1080));
    }

    #[test]
    fn exact_match_full_res_is_perfect() {
        assert!((score(3840, 2160, 1920, 1080) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn portrait_image_on_landscape_scores_low() {
        assert!(score(1080, 1920, 1920, 1080) < 0.35);
    }

    #[test]
    fn portrait_match_beats_landscape_on_portrait_screen() {
        assert!(score(1080, 1920, 1080, 1920) > score(1920, 1080, 1080, 1920) + 0.5);
    }

    #[test]
    fn low_res_is_penalised_but_bounded() {
        let s = score(960, 540, 3840, 2160);
        assert!((0.6..1.0).contains(&s));
    }

    #[test]
    fn degenerate_is_zero() {
        assert_eq!(score(0, 10, 10, 10), 0.0);
    }
}
