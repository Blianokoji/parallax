//! Wallpaper library: Wallhaven search and local files.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Image,
    Video,
    Scene,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    /// Remote thumbnail URL, local path, or scene id.
    pub thumb: String,
    /// Remote full-size URL, local path, or scene id.
    pub src: String,
    pub width: u32,
    pub height: u32,
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
}

#[derive(Deserialize)]
struct WhResponse {
    data: Vec<WhItem>,
    meta: Option<WhMeta>,
}
#[derive(Deserialize)]
struct WhMeta {
    last_page: u32,
}
#[derive(Deserialize)]
struct WhItem {
    id: String,
    dimension_x: u32,
    dimension_y: u32,
    path: String,
    thumbs: WhThumbs,
    #[serde(default)]
    category: String,
}
#[derive(Deserialize)]
struct WhThumbs {
    /// Aspect-preserving thumbnail ("large" is a fixed 3:2 crop).
    original: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub items: Vec<Item>,
    pub last_page: u32,
}

pub fn parse_wallhaven(json: &str) -> Result<Page, String> {
    let r: WhResponse = serde_json::from_str(json).map_err(|e| format!("Unexpected Wallhaven response: {e}"))?;
    Ok(Page {
        last_page: r.meta.map_or(1, |m| m.last_page),
        items: r
            .data
            .into_iter()
            .map(|w| Item {
                title: if w.category.is_empty() { format!("Wallhaven {}", w.id) } else { format!("{} · {}", capitalize(&w.category), w.id) },
                id: format!("wh-{}", w.id),
                kind: Kind::Image,
                thumb: w.thumbs.original,
                src: w.path,
                width: w.dimension_x,
                height: w.dimension_y,
                origin: "wallhaven".into(),
                score: None,
            })
            .collect(),
    })
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub fn wallhaven_url(query: &str, ratio: Option<&str>, page: u32) -> String {
    let mut u = url::Url::parse("https://wallhaven.cc/api/v1/search").expect("static url");
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("purity", "100").append_pair("categories", "110").append_pair("page", &page.max(1).to_string());
        let query = query.trim();
        if query.is_empty() {
            q.append_pair("sorting", "toplist").append_pair("topRange", "1y");
        } else {
            q.append_pair("q", query).append_pair("sorting", "relevance");
        }
        if let Some(r) = ratio {
            q.append_pair("ratios", r);
        }
    }
    u.into()
}

/// Only allow downloads from Wallhaven's full-image host.
pub fn is_allowed_remote(src: &str) -> bool {
    url::Url::parse(src).is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some("w.wallhaven.cc"))
}

/// Ids become cache file names: ASCII alphanumerics, `-` and `_` only.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn kind_for_path(path: &std::path::Path) -> Option<Kind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "bmp" | "webp" | "gif" => Some(Kind::Image),
        "mp4" | "webm" | "mov" | "m4v" => Some(Kind::Video),
        _ => None,
    }
}

/// `ffmpeg`/`ffprobe` without a console flash on Windows.
fn quiet(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

/// ffprobe `csv=s=x:p=0` output, e.g. `3840x2160`.
fn parse_dims(out: &str) -> Option<(u32, u32)> {
    let (w, h) = out.lines().next()?.trim().split_once('x')?;
    let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Blocking. Video size via ffprobe, plus a ≤640px JPEG poster frame cached in
/// `thumb_dir`. Either part is `None`/`(0, 0)` when ffmpeg isn't installed or
/// can't read the file; importing never fails because of it.
pub fn probe_video(video: &std::path::Path, thumb_dir: &std::path::Path) -> ((u32, u32), Option<std::path::PathBuf>) {
    let dims = quiet("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=s=x:p=0"])
        .arg(video)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_dims(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or((0, 0));
    (dims, poster(video, thumb_dir))
}

fn poster(video: &std::path::Path, dir: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    let meta = std::fs::metadata(video).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (video, meta.len(), meta.modified().ok()).hash(&mut h);
    std::fs::create_dir_all(dir).ok()?;
    let hash = h.finish();
    let out = dir.join(format!("{hash:016x}.jpg"));
    if out.is_file() {
        return Some(out);
    }
    // Each run renders to its own temp file and publishes it with an atomic rename, so
    // concurrent import and backfill never see (or clobber) each other's half-written frame.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!("{hash:016x}.{}.{}.part.jpg", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    // Seek 1s in to skip fade-ins; clips shorter than that emit no frame, so retry from the start.
    for seek in ["1", "0"] {
        let status = quiet("ffmpeg")
            .args(["-v", "error", "-y", "-ss", seek, "-i"])
            .arg(video)
            .args(["-frames:v", "1", "-vf", "scale='min(640,iw)':-2", "-q:v", "4"])
            .arg(&tmp)
            .status();
        let Ok(status) = status else {
            let _ = std::fs::remove_file(&tmp);
            return None; // ffmpeg missing
        };
        if status.success() && tmp.is_file() {
            // Another run may have won the race; either result is a complete poster.
            let published = std::fs::rename(&tmp, &out).is_ok();
            let _ = std::fs::remove_file(&tmp); // no-op once renamed
            return (published || out.is_file()).then_some(out);
        }
    }
    let _ = std::fs::remove_file(&tmp);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_output() {
        assert_eq!(parse_dims("3840x2160\n"), Some((3840, 2160)));
        assert_eq!(parse_dims("1920x1080\r\n"), Some((1920, 1080)));
        assert_eq!(parse_dims("0x0"), None);
        assert_eq!(parse_dims("N/A"), None);
        assert_eq!(parse_dims(""), None);
    }

    /// Needs ffmpeg on PATH; silently passes without it (the app degrades the same way).
    #[test]
    fn probes_generated_clip() {
        let dir = std::env::temp_dir().join(format!("parallax-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("t.mp4");
        let made = quiet("ffmpeg").args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=1280x720:rate=10:duration=1"]).arg(&clip).status().is_ok_and(|s| s.success());
        if made {
            let (dims, poster) = probe_video(&clip, &dir.join("thumbs"));
            assert_eq!(dims, (1280, 720));
            let p = poster.expect("poster");
            assert_eq!(p.extension().and_then(|e| e.to_str()), Some("jpg"));
            assert!(imagesize::size(&p).is_ok_and(|s| s.width == 640));
            let leftovers = std::fs::read_dir(dir.join("thumbs")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".part.")).count();
            assert_eq!(leftovers, 0);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    const FIXTURE: &str = r#"{"data":[{"id":"21j5om","category":"general","dimension_x":1080,"dimension_y":1920,
      "path":"https://w.wallhaven.cc/full/21/wallhaven-21j5om.jpg","thumbs":{"original":"https://th.wallhaven.cc/orig/21/21j5om.jpg"}}],
      "meta":{"current_page":1,"last_page":40}}"#;

    #[test]
    fn parses_fixture() {
        let p = parse_wallhaven(FIXTURE).unwrap();
        assert_eq!(p.last_page, 40);
        assert_eq!(p.items[0].id, "wh-21j5om");
        assert_eq!((p.items[0].width, p.items[0].height), (1080, 1920));
        assert_eq!(p.items[0].title, "General · 21j5om");
    }

    #[test]
    fn builds_query() {
        let u = wallhaven_url("  ", Some("9x16"), 2);
        assert!(u.contains("sorting=toplist") && u.contains("ratios=9x16") && u.contains("page=2"));
        assert!(wallhaven_url("night city", None, 1).contains("q=night+city"));
    }

    #[test]
    fn remote_allowlist() {
        assert!(is_allowed_remote("https://w.wallhaven.cc/full/21/x.jpg"));
        assert!(!is_allowed_remote("https://evil.example/x.jpg"));
        assert!(!is_allowed_remote("http://w.wallhaven.cc/x.jpg"));
    }

    #[test]
    fn safe_ids() {
        assert!(is_safe_id("wh-21j5om"));
        assert!(!is_safe_id(r"..\..\evil"));
        assert!(!is_safe_id("C:/x"));
        assert!(!is_safe_id(""));
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_for_path("a/B.MP4".as_ref()), Some(Kind::Video));
        assert_eq!(kind_for_path("a/b.jpeg".as_ref()), Some(Kind::Image));
        assert_eq!(kind_for_path("a/b.txt".as_ref()), None);
    }
}
