//! Loopback HTTP server that streams registered local media with Range support.
//!
//! Tauri's `asset://` protocol answers Range requests in 1000 KiB chunks and
//! bounces each one through the UI thread. This server runs entirely on the
//! async runtime, so 4K video never competes with UI work. It binds
//! `127.0.0.1` only and serves nothing but ids in the registry, behind a
//! per-session random token: `/media/<token>/<id>`.
use crate::library::{is_safe_id, Item, Kind};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::net::{Ipv4Addr, TcpListener as StdListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{timeout, timeout_at, Instant};

const CHUNK: usize = 512 * 1024;
const MAX_HEAD: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 64;
/// One deadline covers the whole request head, keep-alive idle time included.
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
/// A reader that stops draining for this long loses its connection.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

struct Inner {
    token: String,
    port: u16,
    files: RwLock<HashMap<String, PathBuf>>,
    cached: RwLock<HashMap<String, PathBuf>>,
    /// Display-matched video proxies, `px-<key>[-<member>]`. Routes are immutable per id (the
    /// key hashes the source and target), so a swap never changes a response already streaming.
    proxies: RwLock<HashMap<String, PathBuf>>,
}

/// Cheap-to-clone handle: the registry plus the running server's address.
#[derive(Clone)]
pub struct Media(Arc<Inner>);

impl Media {
    /// Binds `127.0.0.1:0` and starts serving on Tauri's async runtime.
    pub fn start() -> std::io::Result<Self> {
        let listener = StdListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|e| std::io::Error::other(e.to_string()))?;
        let token = raw.iter().map(|b| format!("{b:02x}")).collect();
        let media = Media(Arc::new(Inner { token, port: listener.local_addr()?.port(), files: RwLock::default(), cached: RwLock::default(), proxies: RwLock::default() }));
        let server = media.clone();
        tauri::async_runtime::spawn(async move {
            let Ok(listener) = TcpListener::from_std(listener) else { return };
            let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
            loop {
                // Wait for a free slot before accepting: excess clients queue in the OS backlog.
                let Ok(permit) = slots.clone().acquire_owned().await else { return };
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let server = server.clone();
                        tauri::async_runtime::spawn(async move {
                            let _ = server.serve(stream).await;
                            drop(permit);
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        });
        Ok(media)
    }

    /// `http://127.0.0.1:<port>/media/<token>`; append `/<id>`.
    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}/media/{}", self.0.port, self.0.token)
    }

    /// Replaces the whole registry with the routes for `items`: `<id>` for each local
    /// image/video item's file and `thumb-<id>` for a separate poster. Scenes are never
    /// registered. Later items win an id clash.
    pub fn sync<'a>(&self, items: impl IntoIterator<Item = &'a Item>) {
        let mut files = HashMap::new();
        for item in items.into_iter().filter(|i| i.kind != Kind::Scene && i.origin == "local" && is_safe_id(&i.id)) {
            files.insert(item.id.clone(), PathBuf::from(&item.src));
            if item.thumb != item.src {
                files.insert(format!("thumb-{}", item.id), PathBuf::from(&item.thumb));
            }
        }
        *self.0.files.write().unwrap_or_else(|p| p.into_inner()) = files;
    }

    /// Registers a backend-downloaded cached remote video (e.g., Pixabay MP4 in `$APPCACHE/wallpapers`).
    pub fn register_cached(&self, id: &str, path: PathBuf) {
        if is_safe_id(id) {
            self.0.cached.write().unwrap_or_else(|p| p.into_inner()).insert(id.to_owned(), path);
        }
    }

    /// Registers a backend-generated proxy video (`$APPCACHE/proxies`) under `px-…`.
    pub fn register_proxy(&self, id: &str, path: PathBuf) {
        if is_safe_id(id) && id.starts_with("px-") {
            self.0.proxies.write().unwrap_or_else(|p| p.into_inner()).insert(id.to_owned(), path);
        }
    }

    /// Drops every proxy route not in `keep`.
    pub fn sync_proxies(&self, keep: &std::collections::HashSet<String>) {
        self.0.proxies.write().unwrap_or_else(|p| p.into_inner()).retain(|id, _| keep.contains(id));
    }

    pub(crate) fn lookup(&self, id: &str) -> Option<PathBuf> {
        self.0.files.read().unwrap_or_else(|p| p.into_inner()).get(id).cloned()
            .or_else(|| self.0.cached.read().unwrap_or_else(|p| p.into_inner()).get(id).cloned())
            .or_else(|| self.0.proxies.read().unwrap_or_else(|p| p.into_inner()).get(id).cloned())
    }

    /// Serves keep-alive requests until the peer closes, errs, or asks for `Connection: close`.
    async fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(1024);
        loop {
            let head = match read_head(&mut stream, &mut buf).await? {
                Head::Complete(head) => head,
                Head::TooLarge => {
                    respond(&mut stream, 431, &[], false).await?;
                    // Close gracefully: unread request bytes would turn the close into an RST that can eat the 431.
                    let _ = stream.shutdown().await;
                    let _ = timeout(Duration::from_millis(250), tokio::io::copy(&mut (&mut stream).take(64 * 1024), &mut tokio::io::sink())).await;
                    return Ok(());
                }
                Head::Closed => return Ok(()),
            };
            if !self.handle(&mut stream, &head).await? {
                return Ok(());
            }
        }
    }

    /// Answers one request; returns whether the connection may be reused.
    async fn handle(&self, stream: &mut TcpStream, head: &str) -> std::io::Result<bool> {
        let mut lines = head.split("\r\n");
        let mut req = lines.next().unwrap_or_default().split(' ');
        let (method, target, version) = (req.next().unwrap_or_default(), req.next().unwrap_or_default(), req.next().unwrap_or_default());
        if target.is_empty() || !version.starts_with("HTTP/1.") {
            return respond(stream, 400, &[], false).await;
        }
        let (mut range, mut close) = (None, version == "HTTP/1.0");
        for (k, v) in lines.filter_map(|l| l.split_once(':')) {
            if k.eq_ignore_ascii_case("range") {
                range = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("connection") {
                close |= v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"));
            }
        }
        let keep = !close;
        let head_only = method == "HEAD";
        if method != "GET" && !head_only {
            return respond(stream, 405, &[("Allow", "GET, HEAD".into())], false).await;
        }
        let path = target.split(['?', '#']).next().unwrap_or_default();
        let mut parts = path.strip_prefix("/media/").unwrap_or_default().splitn(2, '/');
        let (token, id) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        if !ct_eq(token.as_bytes(), self.0.token.as_bytes()) {
            return respond(stream, 403, &[], false).await;
        }
        let Some(file_path) = self.lookup(id) else { return respond(stream, 404, &[], keep).await };
        let Ok(mut file) = tokio::fs::File::open(&file_path).await else { return respond(stream, 404, &[], keep).await };
        let total = file.metadata().await?.len();

        let mime = content_type(&file_path);
        let cache = if mime.starts_with("video/") { "no-store" } else { "private, max-age=3600" };
        let mut headers = vec![("Accept-Ranges", "bytes".to_string()), ("Content-Type", mime.into()), ("Cache-Control", cache.into()), ("X-Content-Type-Options", "nosniff".into())];
        let (status, start, len) = match parse_range(range.as_deref(), total) {
            RangeSpec::Full => (200, 0, total),
            RangeSpec::Part(s, e) => {
                headers.push(("Content-Range", format!("bytes {s}-{e}/{total}")));
                (206, s, e - s + 1)
            }
            RangeSpec::Unsatisfiable => return respond(stream, 416, &[("Content-Range", format!("bytes */{total}"))], keep).await,
        };
        headers.push(("Connection", if keep { "keep-alive" } else { "close" }.into()));
        respond_head(stream, status, &headers, len).await?;
        if head_only || len == 0 {
            return Ok(keep);
        }
        file.seek(SeekFrom::Start(start)).await?;
        let mut chunk = vec![0u8; CHUNK];
        let mut left = len;
        while left > 0 {
            let want = chunk.len().min(left as usize);
            let n = file.read(&mut chunk[..want]).await?;
            if n == 0 {
                // File shrank under us: the declared length can't be met, so drop the connection.
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            write(stream, &chunk[..n]).await?;
            left -= n as u64;
        }
        Ok(keep)
    }
}

enum Head {
    Complete(String),
    TooLarge,
    Closed,
}

/// Reads one request head into `buf` (keeping any pipelined bytes after it) under a
/// single deadline, never buffering more than `MAX_HEAD + 1` bytes.
async fn read_head(stream: &mut TcpStream, buf: &mut Vec<u8>) -> std::io::Result<Head> {
    let deadline = Instant::now() + HEAD_TIMEOUT;
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let end = i + 4;
            if end > MAX_HEAD {
                return Ok(Head::TooLarge);
            }
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            buf.drain(..end);
            return Ok(Head::Complete(head));
        }
        if buf.len() >= MAX_HEAD {
            return Ok(Head::TooLarge);
        }
        let mut scratch = [0u8; 4096];
        let want = scratch.len().min(MAX_HEAD + 1 - buf.len());
        match timeout_at(deadline, stream.read(&mut scratch[..want])).await {
            Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&scratch[..n]),
            _ => return Ok(Head::Closed),
        }
    }
}

/// `write_all` that gives up on a peer that stopped reading.
async fn write(s: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    timeout(WRITE_TIMEOUT, s.write_all(bytes)).await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// Parsed `Range` header against a known file length.
#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    Full,
    /// Inclusive byte offsets, already clamped to the file.
    Part(u64, u64),
    Unsatisfiable,
}

/// `bytes=a-b`, `bytes=a-`, `bytes=-n`. Anything malformed or multi-range is
/// ignored (served in full), as RFC 9110 allows.
fn parse_range(header: Option<&str>, total: u64) -> RangeSpec {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else { return RangeSpec::Full };
    let Some((a, b)) = spec.split_once('-').filter(|_| !spec.contains(',')) else { return RangeSpec::Full };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        return match b.parse::<u64>() {
            Err(_) => RangeSpec::Full,
            Ok(n) if n == 0 || total == 0 => RangeSpec::Unsatisfiable,
            Ok(n) => RangeSpec::Part(total.saturating_sub(n), total - 1),
        };
    }
    let Ok(start) = a.parse::<u64>() else { return RangeSpec::Full };
    let end = if b.is_empty() { Some(u64::MAX) } else { b.parse::<u64>().ok() };
    match end {
        None => RangeSpec::Full,
        Some(e) if e < start => RangeSpec::Full,
        _ if start >= total => RangeSpec::Unsatisfiable,
        Some(e) => RangeSpec::Part(start, e.min(total - 1)),
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        _ => "application/octet-stream",
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        _ => "Request Header Fields Too Large",
    }
}

async fn respond_head(s: &mut TcpStream, status: u16, headers: &[(&str, String)], len: u64) -> std::io::Result<()> {
    let mut out = format!("HTTP/1.1 {status} {}\r\nContent-Length: {len}\r\n", reason(status));
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    write(s, out.as_bytes()).await
}

/// Body-less response; returns `keep_alive` for the caller to propagate.
async fn respond(s: &mut TcpStream, status: u16, headers: &[(&str, String)], keep_alive: bool) -> std::io::Result<bool> {
    let mut all = headers.to_vec();
    all.push(("Cache-Control", "no-store".into()));
    all.push(("Connection", if keep_alive { "keep-alive" } else { "close" }.into()));
    respond_head(s, status, &all, 0).await?;
    Ok(keep_alive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range(None, 1000), RangeSpec::Full);
        assert_eq!(parse_range(Some("bytes=0-100"), 1000), RangeSpec::Part(0, 100));
        assert_eq!(parse_range(Some("bytes=100-"), 1000), RangeSpec::Part(100, 999));
        assert_eq!(parse_range(Some("bytes=-50"), 1000), RangeSpec::Part(950, 999));
        assert_eq!(parse_range(Some("bytes=-5000"), 1000), RangeSpec::Part(0, 999));
        assert_eq!(parse_range(Some("bytes=900-5000"), 1000), RangeSpec::Part(900, 999));
    }

    #[test]
    fn rejects_unsatisfiable_and_ignores_malformed() {
        assert_eq!(parse_range(Some("bytes=1000-"), 1000), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=2000-3000"), 1000), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 1000), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-1"), 0), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=5-2"), 1000), RangeSpec::Full);
        assert_eq!(parse_range(Some("bytes=abc-"), 1000), RangeSpec::Full);
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 1000), RangeSpec::Full);
        assert_eq!(parse_range(Some("items=0-1"), 1000), RangeSpec::Full);
        assert_eq!(parse_range(Some("bytes=-"), 1000), RangeSpec::Full);
    }

    #[test]
    fn content_types() {
        assert_eq!(content_type(Path::new("a/B.MP4")), "video/mp4");
        assert_eq!(content_type(Path::new("a.mov")), "video/quicktime");
        assert_eq!(content_type(Path::new("a.jpg")), "image/jpeg");
        assert_eq!(content_type(Path::new("a.exe")), "application/octet-stream");
    }

    fn local(id: &str, src: &str, thumb: &str, origin: &str) -> Item {
        Item { id: id.into(), kind: crate::library::Kind::Video, title: "t".into(), thumb: thumb.into(), src: src.into(), width: 0, height: 0, origin: origin.into(), score: None }
    }

    /// Sends raw bytes, then reads until the server closes. A server that idles instead
    /// (ignoring `Connection: close`) trips the 2 s read timeout. A reset after the response
    /// is tolerated: the server may close with request bytes unread.
    fn exchange(media: &Media, request: &[u8]) -> Vec<u8> {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", media.0.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = s.write_all(request);
        let mut raw = Vec::new();
        if let Err(e) = s.read_to_end(&mut raw) {
            assert!(!matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut), "server must close the connection instead of idling");
        }
        raw
    }

    /// One raw HTTP exchange; returns (status line, headers lowercased, body).
    fn fetch(media: &Media, method: &str, path: &str, range: Option<&str>) -> (String, String, Vec<u8>) {
        let r = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
        let raw = exchange(media, format!("{method} {path} HTTP/1.1\r\nHost: x\r\n{r}Connection: close\r\n\r\n").as_bytes());
        let i = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("response head") + 4;
        let head = String::from_utf8_lossy(&raw[..i]).to_string();
        let (status, headers) = head.split_once("\r\n").unwrap();
        (status.to_string(), headers.to_ascii_lowercase(), raw[i..].to_vec())
    }

    #[test]
    fn serves_ranges_and_refuses_the_rest() {
        let dir = std::env::temp_dir().join(format!("parallax-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mp4");
        // Larger than CHUNK so streaming crosses chunk boundaries.
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, &data).unwrap();

        let media = Media::start().unwrap();
        media.sync(&[local("local-0", file.to_str().unwrap(), file.to_str().unwrap(), "local")]);
        let base = media.base();
        let route = base.strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap().1.to_string();
        let url = |id: &str| format!("/{route}/{id}");

        let (st, h, body) = fetch(&media, "GET", &url("local-0"), None);
        assert_eq!(st, "HTTP/1.1 200 OK");
        // Large local videos must never be copied into WebView2's HTTP cache.
        assert!(h.contains("accept-ranges: bytes") && h.contains("content-type: video/mp4") && h.contains("cache-control: no-store"));
        assert!(!h.contains("max-age"));
        assert_eq!(body, data);

        let (st, h, body) = fetch(&media, "GET", &url("local-0"), Some("bytes=1000-200999"));
        assert_eq!(st, "HTTP/1.1 206 Partial Content");
        assert!(h.contains("content-range: bytes 1000-200999/300000") && h.contains("content-length: 200000"));
        assert_eq!(body, &data[1000..201_000]);

        let (_, h, body) = fetch(&media, "GET", &url("local-0"), Some("bytes=-50"));
        assert!(h.contains("content-range: bytes 299950-299999/300000"));
        assert_eq!(body, &data[299_950..]);

        let (st, h, body) = fetch(&media, "HEAD", &url("local-0"), Some("bytes=0-9"));
        assert_eq!(st, "HTTP/1.1 206 Partial Content");
        assert!(h.contains("content-length: 10") && body.is_empty());

        let (st, h, _) = fetch(&media, "GET", &url("local-0"), Some("bytes=300000-"));
        assert_eq!(st, "HTTP/1.1 416 Range Not Satisfiable");
        assert!(h.contains("content-range: bytes */300000"));

        assert_eq!(fetch(&media, "GET", &format!("/media/{}/local-0", "0".repeat(32)), None).0, "HTTP/1.1 403 Forbidden");
        assert_eq!(fetch(&media, "GET", "/media/local-0", None).0, "HTTP/1.1 403 Forbidden");
        assert_eq!(fetch(&media, "GET", &url("local-9"), None).0, "HTTP/1.1 404 Not Found");
        assert_eq!(fetch(&media, "GET", &url("..%2F..%2Fsecret"), None).0, "HTTP/1.1 404 Not Found");
        assert_eq!(fetch(&media, "POST", &url("local-0"), None).0, "HTTP/1.1 405 Method Not Allowed");

        media.sync(&[]);
        assert_eq!(fetch(&media, "GET", &url("local-0"), None).0, "HTTP/1.1 404 Not Found");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn registry_holds_only_backend_owned_local_items() {
        let media = Media::start().unwrap();
        media.sync(&[local("../evil", "x", "x", "local"), local("local-2", "w.mp4", "w.mp4", "wallhaven")]);
        assert!(media.lookup("../evil").is_none() && media.lookup("local-2").is_none());
        media.sync(&[local("local-1", "v.mp4", "p.jpg", "local")]);
        assert_eq!(media.lookup("local-1"), Some(PathBuf::from("v.mp4")));
        assert_eq!(media.lookup("thumb-local-1"), Some(PathBuf::from("p.jpg")));
        // A later sync replaces everything: stale routes disappear, a clashing id goes to the later item.
        media.sync(&[local("local-1", "a.mp4", "a.mp4", "local"), local("local-1", "b.mp4", "b.mp4", "local")]);
        assert_eq!(media.lookup("local-1"), Some(PathBuf::from("b.mp4")));
        assert!(media.lookup("thumb-local-1").is_none());
        media.sync(&[]);
        assert!(media.lookup("local-1").is_none());
    }

    #[test]
    fn images_stay_cacheable_and_every_video_type_is_no_store() {
        let dir = std::env::temp_dir().join(format!("parallax-media-cc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let media = Media::start().unwrap();
        let route = media.base().strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap().1.to_string();
        for (i, name) in ["a.jpg", "a.png", "a.mp4", "a.m4v", "a.webm", "a.mov"].into_iter().enumerate() {
            let file = dir.join(name);
            std::fs::write(&file, b"0123456789").unwrap();
            let id = format!("local-{i}");
            media.register_cached(&id, file);
            let (st, h, _) = fetch(&media, "GET", &format!("/{route}/{id}"), None);
            assert_eq!(st, "HTTP/1.1 200 OK", "{name}");
            if name.ends_with("jpg") || name.ends_with("png") {
                assert!(h.contains("cache-control: private, max-age=3600"), "{name}");
            } else {
                assert!(h.contains("cache-control: no-store") && !h.contains("max-age"), "{name}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn proxy_routes_are_separate_validated_and_evictable() {
        let media = Media::start().unwrap();
        media.register_proxy("px-0123456789abcdef", PathBuf::from("a.mp4"));
        media.register_proxy("px-0123456789abcdef-1", PathBuf::from("b.mp4"));
        // Only `px-` ids with safe characters are accepted; originals can't be shadowed.
        media.register_proxy("local-1", PathBuf::from("evil.mp4"));
        media.register_proxy("px-../x", PathBuf::from("evil.mp4"));
        assert_eq!(media.lookup("px-0123456789abcdef"), Some(PathBuf::from("a.mp4")));
        assert_eq!(media.lookup("px-0123456789abcdef-1"), Some(PathBuf::from("b.mp4")));
        assert!(media.lookup("local-1").is_none() && media.lookup("px-../x").is_none());
        // Library syncs never touch proxies; proxy syncs never touch the library.
        media.sync(&[local("local-1", "v.mp4", "v.mp4", "local")]);
        assert_eq!(media.lookup("px-0123456789abcdef"), Some(PathBuf::from("a.mp4")));
        media.sync_proxies(&std::collections::HashSet::from(["px-0123456789abcdef-1".to_string()]));
        assert!(media.lookup("px-0123456789abcdef").is_none());
        assert_eq!(media.lookup("px-0123456789abcdef-1"), Some(PathBuf::from("b.mp4")));
        assert_eq!(media.lookup("local-1"), Some(PathBuf::from("v.mp4")));
        media.sync_proxies(&Default::default());
        assert!(media.lookup("px-0123456789abcdef-1").is_none());
    }

    #[test]
    fn honors_connection_close_quickly() {
        let started = std::time::Instant::now();
        let media = Media::start().unwrap();
        let raw = String::from_utf8(exchange(&media, b"GET /media/x/y HTTP/1.1\r\nConnection: Keep-Alive, Close\r\n\r\n")).unwrap();
        assert!(raw.starts_with("HTTP/1.1 403 Forbidden") && raw.to_ascii_lowercase().contains("connection: close"));
        let raw = String::from_utf8(exchange(&media, b"GET /media/x/y HTTP/1.0\r\n\r\n")).unwrap();
        assert!(raw.starts_with("HTTP/1.1 403"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn closes_after_success_when_asked_and_keeps_alive_otherwise() {
        let dir = std::env::temp_dir().join(format!("parallax-media-ka-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("c.mp4");
        std::fs::write(&file, b"0123456789").unwrap();
        let media = Media::start().unwrap();
        let path = file.to_str().unwrap();
        media.sync(&[local("local-0", path, path, "local")]);
        let route = media.base().strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap().1.to_string();

        let raw = exchange(&media, format!("GET /{route}/local-0 HTTP/1.1\r\nConnection: close\r\n\r\n").as_bytes());
        let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
        assert!(text.starts_with("http/1.1 200") && text.contains("connection: close") && text.ends_with("0123456789"));

        let mut s = std::net::TcpStream::connect(("127.0.0.1", media.0.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        for _ in 0..2 {
            write!(s, "GET /{route}/local-0 HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let (mut got, mut byte) = (Vec::new(), [0u8; 1]);
            while !got.ends_with(b"0123456789") {
                assert_eq!(s.read(&mut byte).unwrap(), 1, "connection stayed open");
                got.push(byte[0]);
            }
            assert!(String::from_utf8_lossy(&got).to_ascii_lowercase().contains("connection: keep-alive"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_oversized_and_malformed_heads() {
        let media = Media::start().unwrap();
        // Terminator present, but past the limit: must not be parsed.
        let big = format!("GET /media/x/y HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert!(String::from_utf8_lossy(&exchange(&media, big.as_bytes())).starts_with("HTTP/1.1 431"));
        // No terminator at all, and more bytes than we are willing to buffer.
        let endless = format!("GET /media/x/y HTTP/1.1\r\nX: {}", "a".repeat(MAX_HEAD * 2));
        assert!(String::from_utf8_lossy(&exchange(&media, endless.as_bytes())).starts_with("HTTP/1.1 431"));
        assert!(String::from_utf8_lossy(&exchange(&media, b"nonsense\r\n\r\n")).starts_with("HTTP/1.1 400"));
    }
}
