//! Fit score: how well an image of (iw, ih) fills a screen of (sw, sh).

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

#[cfg(test)]
mod tests {
    use super::score;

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
