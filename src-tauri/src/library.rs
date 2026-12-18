//! Wallpaper library: online sources and local files.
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub items: Vec<Item>,
    pub last_page: u32,
}

pub fn parse_wallhaven(json: &str) -> Result<Page, String> {
    let r: WhResponse =
        serde_json::from_str(json).map_err(|e| format!("Unexpected Wallhaven response: {e}"))?;
    Ok(Page {
        last_page: r.meta.map_or(1, |m| m.last_page),
        items: r
            .data
            .into_iter()
            .map(|w| Item {
                title: if w.category.is_empty() {
                    format!("Wallhaven {}", w.id)
                } else {
                    format!("{} · {}", capitalize(&w.category), w.id)
                },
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
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

pub fn wallhaven_url(query: &str, ratio: Option<&str>, page: u32) -> String {
    let mut u = url::Url::parse("https://wallhaven.cc/api/v1/search").expect("static url");
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("purity", "100")
            .append_pair("categories", "110")
            .append_pair("page", &page.max(1).to_string());
        let query = query.trim();
        if query.is_empty() {
            q.append_pair("sorting", "toplist")
                .append_pair("topRange", "1y");
        } else {
            q.append_pair("q", query)
                .append_pair("sorting", "relevance");
        }
        if let Some(r) = ratio {
            q.append_pair("ratios", r);
        }
    }
    u.into()
}

const PAGE_SIZE: u32 = 24;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Wallhaven,
    Wikimedia,
    Cma,
    Pixabay,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Wallhaven => "Wallhaven",
            Self::Wikimedia => "Wikimedia",
            Self::Cma => "Cleveland Art",
            Self::Pixabay => "Pixabay Video",
        }
    }

    pub fn url(
        self,
        query: &str,
        screen: (u32, u32),
        match_ratio: bool,
        page: u32,
        key: Option<&str>,
    ) -> Result<String, String> {
        let query = query.trim();
        let (width, height) = screen;
        let offset = (u64::from(page.max(1)) - 1) * u64::from(PAGE_SIZE);
        let endpoint = match self {
            Self::Wallhaven => {
                let ratio = match_ratio.then(|| crate::monitors::nearest_ratio(width, height).1);
                return Ok(wallhaven_url(query, ratio, page));
            }
            Self::Wikimedia => "https://commons.wikimedia.org/w/api.php",
            Self::Cma => "https://openaccess-api.clevelandart.org/api/artworks/",
            Self::Pixabay => "https://pixabay.com/api/videos/",
        };
        let mut url = url::Url::parse(endpoint).expect("static URL");
        {
            let mut params = url.query_pairs_mut();
            match self {
                Self::Wikimedia => {
                    let search = if query.is_empty() {
                        r#"incategory:"Featured_pictures_on_Wikimedia_Commons""#
                    } else {
                        query
                    };
                    params.extend_pairs([
                        ("action", "query"),
                        ("format", "json"),
                        ("generator", "search"),
                        ("gsrnamespace", "6"),
                        ("gsrlimit", &PAGE_SIZE.to_string()),
                        ("gsroffset", &offset.to_string()),
                        ("prop", "imageinfo"),
                        ("iiprop", "url|size|mime"),
                        ("iiurlwidth", "600"),
                        (
                            "gsrsearch",
                            &format!("{search} filemime:image/jpeg filew:>1080 fileh:>1080"),
                        ),
                    ]);
                }
                Self::Cma => {
                    params.extend_pairs([
                        ("cc0", "1"),
                        ("has_image", "1"),
                        ("limit", &PAGE_SIZE.to_string()),
                        ("skip", &offset.to_string()),
                    ]);
                    if !query.is_empty() {
                        params.append_pair("q", query);
                    }
                }
                Self::Pixabay => {
                    let key = key.ok_or("Add a Pixabay API key to search videos.")?;
                    params.extend_pairs([
                        ("key", key),
                        ("q", query),
                        ("safesearch", "true"),
                        ("per_page", &PAGE_SIZE.to_string()),
                        ("page", &page.max(1).to_string()),
                    ]);
                    if match_ratio {
                        params.extend_pairs([
                            (
                                "orientation",
                                if height > width {
                                    "vertical"
                                } else {
                                    "horizontal"
                                },
                            ),
                            ("min_width", &width.to_string()),
                            ("min_height", &height.to_string()),
                        ]);
                    }
                }
                Self::Wallhaven => unreachable!(),
            }
        }
        Ok(url.into())
    }

    pub fn parse(self, json: &str) -> Result<Page, String> {
        match self {
            Self::Wallhaven => parse_wallhaven(json),
            Self::Wikimedia => parse_wikimedia(json),
            Self::Cma => parse_cma(json),
            Self::Pixabay => parse_pixabay_videos(json),
        }
    }
}

// Keep thumbnail and original dimensions together so fallbacks use the same variant.
#[derive(Deserialize)]
struct Media {
    url: String,
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct WikimediaImage {
    #[serde(flatten)]
    media: Media,
    mime: String,
    thumburl: Option<String>,
}

#[derive(Deserialize)]
struct WikimediaFile {
    pageid: u64,
    title: String,
    #[serde(default)]
    index: u32,
    #[serde(default)]
    imageinfo: Vec<WikimediaImage>,
}

#[derive(Deserialize)]
struct WikimediaQuery {
    #[serde(default)]
    pages: std::collections::BTreeMap<String, WikimediaFile>,
}

#[derive(Deserialize)]
struct WikimediaContinuation {
    gsroffset: u64,
}

#[derive(Deserialize)]
struct WikimediaResponse {
    query: Option<WikimediaQuery>,
    #[serde(rename = "continue")]
    continuation: Option<WikimediaContinuation>,
    error: Option<serde_json::Value>,
}

pub fn parse_wikimedia(json: &str) -> Result<Page, String> {
    let response: WikimediaResponse = parse(json, Source::Wikimedia)?;
    if response.error.is_some() {
        return Err("Wikimedia couldn't complete this search.".into());
    }
    let mut files: Vec<_> = response
        .query
        .into_iter()
        .flat_map(|q| q.pages.into_values())
        .collect();
    files.sort_by_key(|file| file.index);
    let items = files
        .into_iter()
        .filter_map(|file| {
            let image = file.imageinfo.into_iter().next()?;
            if !image.mime.starts_with("image/") {
                return None;
            }
            let thumb = image
                .thumburl
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| image.media.url.clone());
            let title = file
                .title
                .strip_prefix("File:")
                .unwrap_or(&file.title)
                .to_owned();
            Some(Item {
                id: format!("wmc-{}", file.pageid),
                kind: Kind::Image,
                title,
                thumb,
                src: image.media.url,
                width: image.media.width,
                height: image.media.height,
                origin: "wikimedia".into(),
                score: None,
            })
        })
        .collect();
    let last_page = response.continuation.map_or(1, |c| {
        u32::try_from(c.gsroffset / u64::from(PAGE_SIZE) + 1).unwrap_or(u32::MAX)
    });
    Ok(Page { items, last_page })
}

#[derive(Deserialize)]
struct CmaImages {
    web: Option<CmaMedia>,
    print: Option<CmaMedia>,
}

#[derive(Deserialize)]
struct CmaMedia {
    url: String,
    width: Option<CmaDimension>,
    height: Option<CmaDimension>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CmaDimension {
    Number(u32),
    Text(String),
}

impl CmaDimension {
    fn pixels(&self) -> Option<u32> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(value) => value.parse().ok(),
        }
        .filter(|&value| value > 0)
    }
}

#[derive(Deserialize)]
struct CmaArtwork {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    images: Option<CmaImages>,
}

#[derive(Deserialize)]
struct CmaInfo {
    total: u32,
}

#[derive(Deserialize)]
struct CmaResponse {
    data: Vec<CmaArtwork>,
    info: CmaInfo,
}

pub fn parse_cma(json: &str) -> Result<Page, String> {
    let response: CmaResponse = parse(json, Source::Cma)?;
    let items = response
        .data
        .into_iter()
        .filter_map(|artwork| {
            let images = artwork.images?;
            let web = images.web.filter(|image| !image.url.is_empty())?;
            let thumb = web.url.clone();
            let (src, width, height) = match images.print.filter(|image| !image.url.is_empty()) {
                Some(print) => (
                    print.url,
                    print
                        .width
                        .as_ref()
                        .and_then(CmaDimension::pixels)
                        .or_else(|| web.width.as_ref()?.pixels()),
                    print
                        .height
                        .as_ref()
                        .and_then(CmaDimension::pixels)
                        .or_else(|| web.height.as_ref()?.pixels()),
                ),
                None => (
                    web.url,
                    web.width.as_ref().and_then(CmaDimension::pixels),
                    web.height.as_ref().and_then(CmaDimension::pixels),
                ),
            };
            let (width, height) = match (width, height) {
                (Some(w), Some(h)) => (w, h),
                _ => (0, 0),
            };
            let title = artwork
                .title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| format!("Cleveland Art {}", artwork.id));
            Some(Item {
                id: format!("cma-{}", artwork.id),
                kind: Kind::Image,
                title,
                thumb,
                src,
                width,
                height,
                origin: "cma".into(),
                score: None,
            })
        })
        .collect();
    Ok(Page {
        items,
        last_page: response.info.total.div_ceil(PAGE_SIZE).max(1),
    })
}

#[derive(Deserialize)]
struct PixabayVariant {
    #[serde(flatten)]
    media: Media,
    thumbnail: Option<String>,
}

#[derive(Deserialize)]
struct PixabayVariants {
    large: Option<PixabayVariant>,
    medium: Option<PixabayVariant>,
}

#[derive(Deserialize)]
struct PixabayHit {
    id: u64,
    #[serde(default)]
    tags: String,
    picture_id: Option<String>,
    videos: PixabayVariants,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PixabayResponse {
    hits: Vec<PixabayHit>,
    total_hits: u32,
}

pub fn parse_pixabay_videos(json: &str) -> Result<Page, String> {
    let response: PixabayResponse = parse(json, Source::Pixabay)?;
    let items = response
        .hits
        .into_iter()
        .filter_map(|hit| {
            let video = hit
                .videos
                .large
                .into_iter()
                .chain(hit.videos.medium)
                .find(|variant| !variant.media.url.is_empty())?;
            let thumb = video
                .thumbnail
                .filter(|url| !url.is_empty())
                .or_else(|| {
                    hit.picture_id
                        .map(|id| format!("https://i.vimeocdn.com/video/{id}_640x360.jpg"))
                })
                .unwrap_or_default();
            let title = if hit.tags.is_empty() {
                format!("Pixabay {}", hit.id)
            } else {
                hit.tags
            };
            Some(Item {
                id: format!("pxv-{}", hit.id),
                kind: Kind::Video,
                title,
                thumb,
                src: video.media.url,
                width: video.media.width,
                height: video.media.height,
                origin: "pixabay".into(),
                score: None,
            })
        })
        .collect();
    Ok(Page {
        items,
        last_page: response.total_hits.div_ceil(PAGE_SIZE).max(1),
    })
}

fn parse<'a, T: Deserialize<'a>>(json: &'a str, source: Source) -> Result<T, String> {
    serde_json::from_str(json).map_err(|e| format!("Unexpected {} response: {e}", source.name()))
}

fn is_media_host(url: &url::Url) -> bool {
    url.scheme() == "https"
        && matches!(
            url.host_str(),
            Some(
                "w.wallhaven.cc"
                    | "th.wallhaven.cc"
                    | "upload.wikimedia.org"
                    | "openaccess-cdn.clevelandart.org"
                    | "cdn.pixabay.com"
                    | "pixabay.com"
                    | "i.vimeocdn.com"
            )
        )
}

pub fn is_allowed_remote(src: &str) -> bool {
    url::Url::parse(src).is_ok_and(|url| is_media_host(&url))
}

pub fn is_allowed_redirect(url: &url::Url) -> bool {
    is_media_host(url)
        || (url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("wallhaven.cc" | "commons.wikimedia.org" | "openaccess-api.clevelandart.org")
            ))
}

/// Ids become cache file names: ASCII alphanumerics, `-` and `_` only.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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
    fn parses_wikimedia_search_order_and_thumbnail_fallback() {
        let page = parse_wikimedia(r#"{
          "continue":{"gsroffset":48,"continue":"gsroffset||"},
          "query":{"pages":{
            "1":{"pageid":1,"title":"File:Second.jpg","index":2,"imageinfo":[
              {"url":"https://upload.wikimedia.org/second.jpg","width":2000,"height":1200,"mime":"image/jpeg"}]},
            "9":{"pageid":9,"title":"File:First.jpg","index":1,"imageinfo":[
              {"url":"https://upload.wikimedia.org/first.jpg","thumburl":"https://upload.wikimedia.org/thumb/first.jpg","width":1200,"height":2400,"mime":"image/jpeg"}]},
            "3":{"pageid":3,"title":"File:Video.webm","index":3,"imageinfo":[
              {"url":"https://upload.wikimedia.org/video.webm","width":1920,"height":1080,"mime":"video/webm"}]}
          }}
        }"#).unwrap();
        assert_eq!(page.last_page, 3);
        assert_eq!(page.items.len(), 2);
        let first = &page.items[0];
        assert_eq!(first.id, "wmc-9");
        assert_eq!(first.title, "First.jpg");
        assert_eq!(first.kind, Kind::Image);
        assert_eq!(first.origin, "wikimedia");
        assert_eq!((first.width, first.height), (1200, 2400));
        assert!(first.thumb.ends_with("/thumb/first.jpg"));
        assert_eq!(page.items[1].thumb, page.items[1].src);
    }

    #[test]
    fn parses_cma_print_and_web_dimensions() {
        let page = parse_cma(r#"{
          "info":{"total":25},
          "data":[
            {"id":10,"title":"Print","images":{
              "web":{"url":"https://openaccess-cdn.clevelandart.org/web.jpg","width":640,"height":480},
              "print":{"url":"https://openaccess-cdn.clevelandart.org/print.jpg","width":"2560","height":"1920"}}},
            {"id":11,"title":"Web","images":{
              "web":{"url":"https://openaccess-cdn.clevelandart.org/web.jpg","width":640,"height":480}}},
            {"id":12,"title":"No image","images":null}
          ]
        }"#).unwrap();
        assert_eq!(page.last_page, 2);
        assert_eq!(page.items.len(), 2);
        let print = &page.items[0];
        assert_eq!(print.id, "cma-10");
        assert_eq!(print.origin, "cma");
        assert_eq!(print.kind, Kind::Image);
        assert!(print.thumb.ends_with("/web.jpg"));
        assert!(print.src.ends_with("/print.jpg"));
        assert_eq!((print.width, print.height), (2560, 1920));
        let web = &page.items[1];
        assert_eq!(web.src, web.thumb);
        assert_eq!((web.width, web.height), (640, 480));
    }

    #[test]
    fn parses_pixabay_variant_and_both_thumbnail_formats() {
        let page = parse_pixabay_videos(r#"{
          "totalHits":49,"hits":[
            {"id":20,"tags":"water","videos":{
              "large":{"url":"https://cdn.pixabay.com/large.mp4","width":2160,"height":3840,"thumbnail":"https://cdn.pixabay.com/poster.jpg"},
              "medium":{"url":"https://cdn.pixabay.com/medium.mp4","width":1080,"height":1920}}},
            {"id":21,"picture_id":"567", "videos":{
              "large":{"url":"","width":0,"height":0},
              "medium":{"url":"https://cdn.pixabay.com/medium.mp4","width":1920,"height":1080}}}
          ]
        }"#).unwrap();
        assert_eq!(page.last_page, 3);
        let large = &page.items[0];
        assert_eq!(large.id, "pxv-20");
        assert_eq!(large.kind, Kind::Video);
        assert_eq!(large.origin, "pixabay");
        assert_eq!((large.width, large.height), (2160, 3840));
        assert!(large.src.ends_with("/large.mp4"));
        assert!(large.thumb.ends_with("/poster.jpg"));
        let medium = &page.items[1];
        assert!(medium.src.ends_with("/medium.mp4"));
        assert_eq!(medium.thumb, "https://i.vimeocdn.com/video/567_640x360.jpg");
    }

    #[test]
    fn remote_allowlist() {
        for host in [
            "w.wallhaven.cc",
            "th.wallhaven.cc",
            "upload.wikimedia.org",
            "openaccess-cdn.clevelandart.org",
            "cdn.pixabay.com",
            "pixabay.com",
            "i.vimeocdn.com",
        ] {
            assert!(is_allowed_remote(&format!("https://{host}/media")));
            assert!(!is_allowed_remote(&format!("http://{host}/media")));
            assert!(!is_allowed_remote(&format!(
                "https://{host}.evil.com/media"
            )));
        }
        for host in [
            "wallhaven.cc",
            "commons.wikimedia.org",
            "openaccess-api.clevelandart.org",
        ] {
            let url = format!("https://{host}/api");
            assert!(!is_allowed_remote(&url));
            assert!(is_allowed_redirect(&url::Url::parse(&url).unwrap()));
        }
        assert!(!is_allowed_remote(
            "https://upload.wikimedia.org@evil.example/x.jpg"
        ));
        assert!(!is_allowed_remote("https://evil.example/x.jpg"));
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
