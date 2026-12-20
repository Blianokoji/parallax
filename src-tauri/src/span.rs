//! Static spans: decode once, map each member display's slice of the union straight into
//! source-image space, and stage one tile per member. No union-sized bitmap is ever built.
use crate::config::Fit;
use crate::desktop::Rect;
use image::RgbImage;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// `#0e1013`, the drafting-sheet ground: bands a Fit (contain) span leaves empty.
pub const MATTE: [u8; 3] = [0x0e, 0x10, 0x13];

/// Where the image lands in union space: top-left `(ox, oy)` and per-axis scale. Shared with
/// the video proxies (`proxy.rs`) so a span or display fits video exactly as it fits images.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Placement {
    pub ox: f64,
    pub oy: f64,
    pub sx: f64,
    pub sy: f64,
}

pub(crate) fn placement((iw, ih): (u32, u32), (uw, uh): (u32, u32), fit: Fit) -> Placement {
    let (iw, ih, uw, uh) = (f64::from(iw), f64::from(ih), f64::from(uw), f64::from(uh));
    let s = match fit {
        Fit::Fill => return Placement { ox: 0.0, oy: 0.0, sx: uw / iw, sy: uh / ih },
        Fit::Cover => (uw / iw).max(uh / ih),
        Fit::Contain => (uw / iw).min(uh / ih),
    };
    Placement { ox: (uw - iw * s) / 2.0, oy: (uh - ih * s) / 2.0, sx: s, sy: s }
}

/// First source index and normalised weights for one output pixel; `None` is matte.
type Tap = Option<(u32, Vec<f32>)>;

/// Triangle-filter taps for output pixels `start..start + n` of one axis (union coordinates).
/// The filter widens with the downscale factor, so shrinking averages instead of aliasing,
/// and is plain linear interpolation when enlarging.
fn taps(start: i64, n: u32, origin: f64, scale: f64, src_len: u32) -> Vec<Tap> {
    let radius = (1.0 / scale).max(1.0);
    let last = i64::from(src_len) - 1;
    (0..n)
        .map(|i| {
            let rel = (start + i64::from(i)) as f64 + 0.5 - origin;
            if rel < 0.0 || rel >= f64::from(src_len) * scale {
                return None;
            }
            let c = rel / scale;
            let lo = ((c - radius - 0.5).floor() as i64).clamp(0, last);
            let hi = ((c + radius - 0.5).ceil() as i64).clamp(0, last);
            let mut weights: Vec<f32> = (lo..=hi).map(|j| (1.0 - ((j as f64 + 0.5) - c).abs() / radius).max(0.0) as f32).collect();
            let sum: f32 = weights.iter().sum();
            if sum <= 0.0 {
                return Some(((c.floor() as i64).clamp(0, last) as u32, vec![1.0]));
            }
            weights.iter_mut().for_each(|w| *w /= sum);
            Some((lo as u32, weights))
        })
        .collect()
}

/// The tile for the member at union-local `(mx, my)` sized `w × h`, for a union of `union` px.
pub fn slice(src: &RgbImage, union: (u32, u32), (mx, my, w, h): (i64, i64, u32, u32), fit: Fit) -> RgbImage {
    let p = placement(src.dimensions(), union, fit);
    let cols = taps(mx, w, p.ox, p.sx, src.width());
    let rows = taps(my, h, p.oy, p.sy, src.height());
    let mut out = RgbImage::from_pixel(w, h, image::Rgb(MATTE));
    let mut acc = vec![[0f32; 3]; w as usize];
    for (y, row) in rows.iter().enumerate() {
        let Some((first, wy)) = row else { continue };
        acc.iter_mut().for_each(|a| *a = [0.0; 3]);
        for (k, &weight_y) in wy.iter().enumerate() {
            let sy = first + k as u32;
            for (a, col) in acc.iter_mut().zip(&cols) {
                let Some((first_x, wx)) = col else { continue };
                for (kx, &weight_x) in wx.iter().enumerate() {
                    let px = src.get_pixel(first_x + kx as u32, sy).0;
                    let weight = weight_x * weight_y;
                    for (channel, value) in a.iter_mut().zip(px) {
                        *channel += weight * f32::from(value);
                    }
                }
            }
        }
        for (x, (a, col)) in acc.iter().zip(&cols).enumerate() {
            if col.is_some() {
                out.put_pixel(x as u32, y as u32, image::Rgb(a.map(|v| v.round().clamp(0.0, 255.0) as u8)));
            }
        }
    }
    out
}

/// Decodes `src` once and writes one PNG per member into `slices_dir/<generation>/`, each
/// published by an atomic rename. Returns the generation and tile paths in `members` order.
/// Nothing is applied here; a failure removes the partial generation.
pub fn stage(src: &Path, slices_dir: &Path, union: Rect, members: &[Rect], fit: Fit) -> Result<(String, Vec<PathBuf>), String> {
    let image = image::ImageReader::open(src)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| format!("Couldn't open the wallpaper: {e}"))?
        .decode()
        .map_err(|e| format!("Couldn't decode the wallpaper: {e}"))?
        .to_rgb8();
    if image.width() == 0 || image.height() == 0 || union.width == 0 || union.height == 0 {
        return Err("The wallpaper or span has no size.".into());
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let generation = format!("{}-{}-{}", crate::now_ms(), std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let dir = slices_dir.join(&generation);
    let result = (|| {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        members
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let local = (i64::from(r.x) - i64::from(union.x), i64::from(r.y) - i64::from(union.y), r.width, r.height);
                let tile = slice(&image, (union.width, union.height), local, fit);
                let path = dir.join(format!("{i}.png"));
                let part = dir.join(format!("{i}.png.part"));
                tile.save_with_format(&part, image::ImageFormat::Png).map_err(|e| format!("Couldn't write a span tile: {e}"))?;
                std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
                Ok(path)
            })
            .collect::<Result<Vec<_>, String>>()
    })();
    match result {
        Ok(paths) => Ok((generation, paths)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

/// Generation directory under `slices_dir` that `path` (a wallpaper path Windows reports) is in.
pub fn generation_of(path: &str, slices_dir: &Path) -> Option<String> {
    let norm = |s: &str| s.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (path, dir) = (norm(path), norm(&slices_dir.to_string_lossy()));
    let rest = path.strip_prefix(&dir)?.strip_prefix('\\')?;
    let (generation, _) = rest.split_once('\\')?;
    (!generation.is_empty()).then(|| generation.to_owned())
}

/// Removes every generation not in `keep`: neither owned by an active span nor still shown.
pub fn cleanup(slices_dir: &Path, keep: &BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(slices_dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !keep.contains(&name) {
            let path = entry.path();
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    /// Every pixel encodes its own position: R = x % 256, G = y % 256, B = x / 256 * 16 + y / 256.
    fn grid(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, (x / 256 * 16 + y / 256) as u8]))
    }

    fn region(img: &RgbImage, x: u32, y: u32, w: u32, h: u32) -> RgbImage {
        image::imageops::crop_imm(img, x, y, w, h).to_image()
    }

    #[test]
    fn fill_at_native_scale_is_pixel_exact() {
        let src = grid(400, 100);
        assert_eq!(slice(&src, (400, 100), (0, 0, 200, 100), Fit::Fill), region(&src, 0, 0, 200, 100));
        assert_eq!(slice(&src, (400, 100), (200, 0, 200, 100), Fit::Fill), region(&src, 200, 0, 200, 100));
    }

    #[test]
    fn negative_origin_and_mixed_heights_map_into_source() {
        // 1920x1200 at (-1920,-60) + 1920x1080 at (0,0), scaled by 1/8: union (-240,-8) 480x150.
        let union = Rect { x: -240, y: -8, width: 480, height: 150 };
        let members = [Rect { x: -240, y: -8, width: 240, height: 150 }, Rect { x: 0, y: 0, width: 240, height: 135 }];
        let src = grid(480, 150);
        for fit in [Fit::Cover, Fit::Fill, Fit::Contain] {
            let tiles: Vec<_> = members.iter().map(|r| slice(&src, (480, 150), (i64::from(r.x - union.x), i64::from(r.y - union.y), r.width, r.height), fit)).collect();
            assert_eq!(tiles[0], region(&src, 0, 0, 240, 150), "{fit:?}");
            assert_eq!(tiles[1], region(&src, 240, 8, 240, 135), "{fit:?}");
        }
    }

    #[test]
    fn contain_mattes_outside_the_image() {
        let src = grid(200, 100);
        let left = slice(&src, (400, 100), (0, 0, 200, 100), Fit::Contain);
        let right = slice(&src, (400, 100), (200, 0, 200, 100), Fit::Contain);
        assert_eq!(*left.get_pixel(99, 50), Rgb(MATTE));
        assert_eq!(region(&left, 100, 0, 100, 100), region(&src, 0, 0, 100, 100));
        assert_eq!(region(&right, 0, 0, 100, 100), region(&src, 100, 0, 100, 100));
        assert_eq!(*right.get_pixel(100, 0), Rgb(MATTE));
    }

    #[test]
    fn tiles_match_the_whole_union_rendered_at_once() {
        // Scaled fits: each member's tile is exactly its part of one continuous union render.
        for (src, fit) in [(grid(800, 300), Fit::Cover), (grid(300, 300), Fit::Contain), (grid(250, 400), Fit::Fill), (grid(160, 40), Fit::Cover)] {
            let whole = slice(&src, (400, 100), (0, 0, 400, 100), fit);
            for x in [0u32, 160, 290] {
                let w = (400 - x).min(130);
                assert_eq!(slice(&src, (400, 100), (i64::from(x), 0, w, 100), fit), region(&whole, x, 0, w, 100), "{fit:?} at {x}");
            }
        }
    }

    #[test]
    fn cover_crops_centre_and_downscales_by_averaging() {
        // 800x200 two-colour stripes (2px period) onto 200x100: cover scale 0.5 crops the
        // middle 400 columns and averages each pair of stripes to grey.
        let src = RgbImage::from_fn(800, 200, |x, _| if x % 2 == 0 { Rgb([0, 0, 0]) } else { Rgb([200, 200, 200]) });
        let tile = slice(&src, (200, 100), (0, 0, 200, 100), Fit::Cover);
        assert!(tile.pixels().all(|p| (95..=105).contains(&p.0[0])), "{:?}", tile.get_pixel(0, 0));
    }

    #[test]
    fn stages_tiles_atomically_and_cleans_old_generations() {
        let root = std::env::temp_dir().join(format!("parallax-span-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("src.png");
        grid(640, 90).save(&src).unwrap();
        let slices = root.join("slices");
        let union = Rect { x: -320, y: 0, width: 640, height: 90 };
        let members = [Rect { x: -320, y: 0, width: 320, height: 90 }, Rect { x: 0, y: 0, width: 320, height: 90 }];
        let (old, _) = stage(&src, &slices, union, &members, Fit::Cover).unwrap();
        let (generation, tiles) = stage(&src, &slices, union, &members, Fit::Cover).unwrap();
        assert_ne!(old, generation);
        assert_eq!(tiles.len(), 2);
        for tile in &tiles {
            assert!(tile.starts_with(slices.join(&generation)));
            assert_eq!(imagesize::size(tile).map(|s| (s.width, s.height)).unwrap(), (320, 90));
        }
        let leftovers = std::fs::read_dir(slices.join(&generation)).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part")).count();
        assert_eq!(leftovers, 0);
        assert_eq!(generation_of(&tiles[1].to_string_lossy(), &slices), Some(generation.clone()));
        assert_eq!(generation_of(&tiles[1].to_string_lossy().to_uppercase(), &slices), Some(generation.clone()));
        assert_eq!(generation_of(&src.to_string_lossy(), &slices), None);
        assert!(stage(&root.join("missing.png"), &slices, union, &members, Fit::Cover).is_err());
        cleanup(&slices, &BTreeSet::from([generation.clone()]));
        assert!(!slices.join(&old).exists());
        assert!(tiles[0].is_file());
        let _ = std::fs::remove_dir_all(root);
    }
}
