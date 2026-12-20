//! Display-matched video proxies. A 4K60 clip with an audio tail costs WebView2 far more than
//! the display needs, so a background worker re-encodes it once per (file, display) into a
//! silent, faststart, closed-GOP H.264 file at the display's size; spans are cut into one
//! file per member in a single decode. Originals are only ever read, never touched.
//!
//! Everything that decides *what* to make is pure (probe parsing, trigger table, sizing, the
//! filter graph, keys) and tested without ffmpeg; the worker around it is the only part that
//! spawns processes.
use crate::config::Fit;
use crate::desktop::Rect;
use crate::library::quiet;
use crate::span::{placement, MATTE};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// Part of every key: bump it to invalidate all proxies and `.failed` markers.
pub const PROXY_VERSION: u32 = 1;
const BUCKETS: [u32; 4] = [720, 1080, 1440, 2160];
/// Proxies are kept at most this large in total (least recently used go first)...
const CACHE_CAP: u64 = 1536 * 1024 * 1024;
/// ...and unreferenced ones are dropped after this long unused.
const CACHE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// `CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS`: encoding must never compete with the desktop.
#[cfg(windows)]
const ENCODE_FLAGS: u32 = 0x0800_4000;

// ---------- probing ----------

/// What the trigger and the filter graph need to know about the source's video stream.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub stream_index: u32,
    /// As displayed: rotation and pixel aspect applied.
    pub width: u32,
    pub height: u32,
    /// As stored; what a stream copy keeps.
    pub coded_width: u32,
    pub coded_height: u32,
    pub codec: String,
    pub pix_fmt: String,
    pub color_transfer: String,
    pub fps: f64,
    /// The video stream's own duration in seconds (audio can be longer).
    pub duration: f64,
    pub bit_rate: Option<u64>,
    pub has_audio: bool,
    pub has_b_frames: bool,
    /// MP4 `moov` before `mdat`; `None` when the file isn't an MP4.
    pub faststart: Option<bool>,
}

fn rational(s: &str) -> Option<f64> {
    let (n, d) = s.split_once(['/', ':'])?;
    let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
    (n > 0.0 && d > 0.0).then(|| n / d)
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn even(v: f64) -> u32 {
    ((v / 2.0).round() as u32 * 2).max(2)
}

/// Parses `ffprobe -show_streams -show_format -of json` output.
pub fn parse_info(json: &str) -> Option<VideoInfo> {
    let v: Value = serde_json::from_str(json).ok()?;
    let streams = v["streams"].as_array()?;
    let video = streams.iter().find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1))?;
    let (cw, ch) = (video["width"].as_u64()? as u32, video["height"].as_u64()? as u32);
    if cw == 0 || ch == 0 {
        return None;
    }
    let rotation = video["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find_map(|d| number(&d["rotation"])))
        .or_else(|| number(&video["tags"]["rotate"]))
        .map_or(0, |r| (r as i64).rem_euclid(360));
    let sar = video["sample_aspect_ratio"].as_str().and_then(rational).unwrap_or(1.0);
    let (w, h) = (f64::from(cw) * sar, f64::from(ch));
    let (w, h) = if rotation == 90 || rotation == 270 { (h, w) } else { (w, h) };
    let fps = ["avg_frame_rate", "r_frame_rate"].iter().find_map(|k| video[*k].as_str().and_then(rational)).unwrap_or(30.0);
    let duration = number(&video["duration"]).or_else(|| number(&v["format"]["duration"])).filter(|d| *d > 0.0)?;
    Some(VideoInfo {
        stream_index: video["index"].as_u64()? as u32,
        width: even(w),
        height: even(h),
        coded_width: cw,
        coded_height: ch,
        codec: video["codec_name"].as_str().unwrap_or_default().to_owned(),
        pix_fmt: video["pix_fmt"].as_str().unwrap_or_default().to_owned(),
        color_transfer: video["color_transfer"].as_str().unwrap_or_default().to_owned(),
        fps,
        duration,
        bit_rate: number(&video["bit_rate"]).or_else(|| number(&v["format"]["bit_rate"])).map(|b| b as u64).filter(|b| *b > 0),
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
        has_b_frames: video["has_b_frames"].as_u64().unwrap_or(0) > 0,
        faststart: None,
    })
}

fn ffprobe_json(path: &Path) -> Option<String> {
    let out = quiet("ffprobe").args(["-v", "error", "-show_streams", "-show_format", "-of", "json"]).arg(path).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Blocking: probes `path` and checks its MP4 layout.
pub fn probe(path: &Path) -> Option<VideoInfo> {
    let mut info = parse_info(&ffprobe_json(path)?)?;
    info.faststart = mp4_is_faststart(path);
    Some(info)
}

/// Whether `ffmpeg` and `ffprobe` can run, checked once per session.
pub fn tools_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| ["ffmpeg", "ffprobe"].iter().all(|t| quiet(t).arg("-version").stdout(Stdio::null()).status().is_ok_and(|s| s.success())))
}

/// Walks an MP4's top-level boxes and reports whether `moov` precedes `mdat` (so playback can
/// start without reading the tail). `None` for anything that doesn't start with `ftyp`.
pub fn mp4_is_faststart(path: &Path) -> Option<bool> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    faststart_of(&mut file, len)
}

fn faststart_of<R: Read + Seek>(r: &mut R, len: u64) -> Option<bool> {
    let mut at = 0u64;
    for n in 0..64 {
        r.seek(SeekFrom::Start(at)).ok()?;
        let mut head = [0u8; 8];
        r.read_exact(&mut head).ok()?;
        let kind = &head[4..8];
        if n == 0 && kind != b"ftyp" {
            return None;
        }
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        match size {
            0 => size = len - at, // runs to the end of the file
            1 => {
                let mut big = [0u8; 8];
                r.read_exact(&mut big).ok()?;
                size = u64::from_be_bytes(big);
            }
            _ => {}
        }
        match kind {
            b"moov" => return Some(true),
            b"mdat" => return Some(false),
            _ => {}
        }
        if size < 8 {
            return None;
        }
        at = at.checked_add(size).filter(|next| *next < len)?;
    }
    None
}

/// 10-, 12- and 16-bit video and HDR transfer curves: re-encoding to 8-bit would wash them out.
pub fn is_hdr_or_high_bitdepth(info: &VideoInfo) -> bool {
    let fmt = info.pix_fmt.to_ascii_lowercase();
    ["10le", "10be", "p010", "12le", "12be", "16le", "16be"].iter().any(|t| fmt.contains(t)) || matches!(info.color_transfer.as_str(), "smpte2084" | "arib-std-b67")
}

// ---------- the trigger ----------

/// What a proxy is for: one display, or the per-member slices of a span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSpec {
    Single { width: u32, height: u32 },
    /// `members` are the member rectangles relative to the union's top-left, in physical order.
    Span { union: (u32, u32), members: Vec<Rect> },
}

impl TargetSpec {
    /// A span's spec from absolute union bounds and member rectangles.
    pub fn span(union: Rect, members: &[Rect]) -> Self {
        TargetSpec::Span {
            union: (union.width, union.height),
            members: members.iter().map(|m| Rect { x: m.x - union.x, y: m.y - union.y, width: m.width, height: m.height }).collect(),
        }
    }

    fn outputs(&self) -> usize {
        match self {
            TargetSpec::Single { .. } => 1,
            TargetSpec::Span { members, .. } => members.len(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub width: u32,
    pub height: u32,
    pub bitrate: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub outputs: Vec<Output>,
    /// Frame rate of the proxy.
    pub fps: f64,
    /// Source is faster than 60 fps: cap it.
    pub cap_fps: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProxyAction {
    /// Play the original: it already suits the display.
    Skip,
    /// Copy the H.264 stream into a silent faststart MP4.
    Remux,
    Transcode(Plan),
}

/// Video bit rate for an output: 8 Mbps at 1920x1080@60, linear in pixels per second.
pub fn bitrate_budget(width: u32, height: u32, fps: f64) -> u64 {
    let scaled = 8_000_000.0 * f64::from(width) * f64::from(height) * fps / (1920.0 * 1080.0 * 60.0);
    scaled.clamp(3_000_000.0, 24_000_000.0) as u64
}

/// The proxy size for a source on a `display`: the fit's scale (cover and fill need the larger
/// axis, contain the smaller), never above 1, then rounded *up* to a height bucket so the
/// result is never softer than the display needs, along the source's aspect.
pub fn single_size(info: &VideoInfo, display: (u32, u32), fit: Fit) -> (u32, u32) {
    let p = placement((info.width, info.height), display, fit);
    let scale = match fit {
        Fit::Fill => p.sx.max(p.sy),
        _ => p.sx,
    }
    .min(1.0);
    let wanted = f64::from(info.height) * scale;
    let bucket = BUCKETS.iter().copied().find(|b| f64::from(*b) >= wanted - 1e-6).unwrap_or(BUCKETS[3]);
    let height = bucket.min(info.height);
    (even(f64::from(info.width) * f64::from(height) / f64::from(info.height)), even(f64::from(height)))
}

/// The trigger table. `file_len` backs up a missing bit rate.
pub fn decide(info: &VideoInfo, file_len: u64, spec: &TargetSpec, fit: Fit) -> ProxyAction {
    if is_hdr_or_high_bitdepth(info) {
        return ProxyAction::Skip;
    }
    let cap_fps = info.fps > 60.5;
    let fps = if cap_fps { 60.0 } else { info.fps };
    match spec {
        TargetSpec::Single { width, height } => {
            let (w, h) = single_size(info, (*width, *height), fit);
            let budget = bitrate_budget(w, h, fps);
            let bit_rate = info.bit_rate.unwrap_or_else(|| (file_len as f64 * 8.0 / info.duration.max(0.001)) as u64);
            let scale = f64::from(h) / f64::from(info.height);
            let suits = scale >= 0.85 && matches!(info.codec.as_str(), "h264" | "vp9") && !cap_fps && bit_rate as f64 <= budget as f64 * 1.5 && !(info.has_b_frames && info.has_audio);
            if suits {
                if (info.has_audio || info.faststart == Some(false)) && info.codec == "h264" {
                    ProxyAction::Remux
                } else {
                    ProxyAction::Skip
                }
            } else {
                ProxyAction::Transcode(Plan { outputs: vec![Output { width: w, height: h, bitrate: budget }], fps, cap_fps })
            }
        }
        TargetSpec::Span { members, .. } => ProxyAction::Transcode(Plan {
            outputs: members.iter().map(|m| Output { width: m.width, height: m.height, bitrate: bitrate_budget(m.width, m.height, fps) }).collect(),
            fps,
            cap_fps,
        }),
    }
}

// ---------- the filter graph ----------

fn scale_flags(cap_fps: bool) -> &'static str {
    if cap_fps {
        ",fps=60"
    } else {
        ""
    }
}

/// `-vf` for a single display.
fn single_filter(out: &Output, cap_fps: bool) -> String {
    format!("scale={}:{}:flags=lanczos,setsar=1{}", out.width, out.height, scale_flags(cap_fps))
}

/// `-filter_complex` for a span: scale the source as `span::placement` places it in union
/// space, crop what spills outside the union (cover) or pad the bands (contain, in the matte
/// colour), `split` once, and crop each member's rectangle. One decode feeds every output.
pub fn span_filter(info: &VideoInfo, union: (u32, u32), members: &[Rect], fit: Fit, cap_fps: bool) -> String {
    let p = placement((info.width, info.height), union, fit);
    let (sw, sh) = (i64::from(even(f64::from(info.width) * p.sx)), i64::from(even(f64::from(info.height) * p.sy)));
    let (uw, uh) = (i64::from(union.0), i64::from(union.1));
    // Even offsets keep chroma aligned for 4:2:0.
    let (ox, oy) = ((uw - sw).div_euclid(4) * 2, (uh - sh).div_euclid(4) * 2);
    let (ix0, iy0, ix1, iy1) = (ox.max(0), oy.max(0), (ox + sw).min(uw), (oy + sh).min(uh));
    let mut chain = format!("[0:{}]scale={sw}:{sh}:flags=lanczos,setsar=1{}", info.stream_index, scale_flags(cap_fps));
    if (ix0 - ox, iy0 - oy, ix1 - ix0, iy1 - iy0) != (0, 0, sw, sh) {
        chain.push_str(&format!(",crop={}:{}:{}:{}", ix1 - ix0, iy1 - iy0, ix0 - ox, iy0 - oy));
    }
    if (ix1 - ix0, iy1 - iy0) != (uw, uh) {
        chain.push_str(&format!(",pad={uw}:{uh}:{ix0}:{iy0}:color=0x{:02x}{:02x}{:02x}", MATTE[0], MATTE[1], MATTE[2]));
    }
    chain.push_str(",format=yuv420p");
    let crops = |input: String, i: usize, m: &Rect| format!("[{input}]crop={}:{}:{}:{}[o{i}]", m.width, m.height, m.x, m.y);
    if members.len() == 1 {
        return format!("{chain}[u];{}", crops("u".into(), 0, &members[0]));
    }
    let labels: String = (0..members.len()).map(|i| format!("[u{i}]")).collect();
    let cuts: Vec<String> = members.iter().enumerate().map(|(i, m)| crops(format!("u{i}"), i, m)).collect();
    format!("{chain},split={}{labels};{}", members.len(), cuts.join(";"))
}

// ---------- encoders and the command line ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoder {
    Nvenc,
    Qsv,
    MediaFoundation,
    X264,
}

impl Encoder {
    const CHAIN: [Encoder; 4] = [Encoder::Nvenc, Encoder::Qsv, Encoder::MediaFoundation, Encoder::X264];

    fn name(self) -> &'static str {
        match self {
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Qsv => "h264_qsv",
            Encoder::MediaFoundation => "h264_mf",
            Encoder::X264 => "libx264",
        }
    }

    fn options(self, bitrate: u64) -> Vec<String> {
        let rate = |extra: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
            v.extend(["-b:v".into(), bitrate.to_string(), "-maxrate".into(), (bitrate * 3 / 2).to_string(), "-bufsize".into(), (bitrate * 2).to_string()]);
            v
        };
        match self {
            Encoder::Nvenc => rate(&["-preset", "p5", "-rc", "vbr", "-cq", "23"]),
            Encoder::Qsv => rate(&["-preset", "medium"]),
            Encoder::MediaFoundation => rate(&[]),
            Encoder::X264 => rate(&["-preset", "veryfast", "-crf", "22", "-threads", "2"]),
        }
    }
}

/// The encoders that really work here, best first. Probed once per session with a 0.1 s
/// synthetic clip, so a listed-but-unusable hardware encoder is never tried for real.
fn working_encoders() -> &'static [Encoder] {
    static CHAIN: OnceLock<Vec<Encoder>> = OnceLock::new();
    CHAIN.get_or_init(|| {
        Encoder::CHAIN
            .into_iter()
            .filter(|e| {
                quiet("ffmpeg")
                    .args(["-hide_banner", "-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc=duration=0.1:size=640x360:rate=30", "-c:v", e.name(), "-pix_fmt", "yuv420p", "-f", "null", "-"])
                    .stdout(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            })
            .collect()
    })
}

/// The full ffmpeg argument list. `enc` is `None` only for a stream copy.
fn encode_args(src: &Path, info: &VideoInfo, spec: &TargetSpec, fit: Fit, action: &ProxyAction, enc: Option<Encoder>, outs: &[PathBuf]) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-v", "error", "-y", "-nostdin", "-i"].iter().map(OsString::from).collect();
    a.push(src.into());
    let push = |a: &mut Vec<OsString>, items: &[&str]| a.extend(items.iter().map(OsString::from));
    let common = |a: &mut Vec<OsString>| push(a, &["-an", "-sn", "-dn", "-map_metadata", "-1"]);
    match action {
        ProxyAction::Remux => {
            push(&mut a, &["-map", &format!("0:{}", info.stream_index)]);
            common(&mut a);
            push(&mut a, &["-c:v", "copy", "-movflags", "+faststart"]);
            a.push(outs[0].clone().into());
        }
        ProxyAction::Transcode(plan) => {
            let enc = enc.expect("a transcode needs an encoder");
            let gop = ((plan.fps.round() as u32) * 2).max(2).to_string();
            let encoded = |a: &mut Vec<OsString>, out: &Output, path: &Path| {
                push(a, &["-c:v", enc.name()]);
                let options = enc.options(out.bitrate);
                push(a, &options.iter().map(String::as_str).collect::<Vec<_>>());
                push(a, &["-profile:v", "high", "-bf", "0", "-g", &gop, "-pix_fmt", "yuv420p", "-movflags", "+faststart"]);
                a.push(path.into());
            };
            match spec {
                TargetSpec::Single { .. } => {
                    push(&mut a, &["-map", &format!("0:{}", info.stream_index)]);
                    common(&mut a);
                    push(&mut a, &["-vf", &single_filter(&plan.outputs[0], plan.cap_fps)]);
                    encoded(&mut a, &plan.outputs[0], &outs[0]);
                }
                TargetSpec::Span { union, members } => {
                    push(&mut a, &["-filter_complex", &span_filter(info, *union, members, fit, plan.cap_fps)]);
                    for (i, (out, path)) in plan.outputs.iter().zip(outs).enumerate() {
                        push(&mut a, &["-map", &format!("[o{i}]")]);
                        common(&mut a);
                        encoded(&mut a, out, path);
                    }
                }
            }
        }
        ProxyAction::Skip => unreachable!("nothing is encoded for a skip"),
    }
    a
}

// ---------- keys, jobs and files ----------

/// FNV-1a: stable across builds and platforms, unlike `DefaultHasher`.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Names a proxy by everything that shapes it: a changed source, display, span or fit gets a
/// new key, so a stale proxy is never reused and a live route never changes meaning.
pub fn proxy_key(canonical_path: &str, file_len: u64, mtime_nanos: u128, spec: &TargetSpec, fit: Fit) -> String {
    format!("{:016x}", fnv1a(format!("v{PROXY_VERSION}|{canonical_path}|{file_len}|{mtime_nanos}|{spec:?}|{fit:?}").as_bytes()))
}

/// One unit of work: optimize `item_id`'s file `src` for `target` (a monitor id or span id).
#[derive(Debug, Clone)]
pub struct Job {
    pub target: String,
    pub item_id: String,
    pub src: PathBuf,
    pub spec: TargetSpec,
    pub fit: Fit,
    pub key: String,
}

impl Job {
    /// `None` when the source can't be read.
    pub fn new(target: &str, item_id: &str, src: &Path, spec: TargetSpec, fit: Fit) -> Option<Job> {
        let meta = std::fs::metadata(src).ok().filter(|m| m.is_file())?;
        let mtime = meta.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos();
        let canonical = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
        let key = proxy_key(&canonical.to_string_lossy(), meta.len(), mtime, &spec, fit);
        Some(Job { target: target.to_owned(), item_id: item_id.to_owned(), src: src.to_path_buf(), spec, fit, key })
    }

    fn stems(&self) -> Vec<String> {
        match self.spec.outputs() {
            1 if matches!(self.spec, TargetSpec::Single { .. }) => vec![self.key.clone()],
            n => (0..n).map(|i| format!("{}-{i}", self.key)).collect(),
        }
    }

    /// Media route ids (`px-…`), one per output, in member order.
    pub fn routes(&self) -> Vec<String> {
        self.stems().iter().map(|s| format!("px-{s}")).collect()
    }

    pub fn outputs(&self, dir: &Path) -> Vec<PathBuf> {
        self.stems().iter().map(|s| dir.join(format!("{s}.mp4"))).collect()
    }

    /// The finished files, when every output exists.
    pub fn ready(&self, dir: &Path) -> Option<Vec<PathBuf>> {
        let files = self.outputs(dir);
        files.iter().all(|f| f.is_file()).then_some(files)
    }

    pub fn failed(&self, dir: &Path) -> bool {
        dir.join(format!("{}.failed", self.key)).is_file()
    }
}

/// Marks `path` as used just now, so least-recently-used pruning keeps it.
pub fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Keeps the cache within [`CACHE_CAP`] and drops unreferenced files unused for
/// [`CACHE_MAX_AGE`]. Files in `keep` (active or staged proxies) are never removed.
pub fn prune(dir: &Path, keep: &HashSet<PathBuf>) {
    prune_with(dir, keep, SystemTime::now(), CACHE_CAP, CACHE_MAX_AGE);
}

fn prune_with(dir: &Path, keep: &HashSet<PathBuf>, now: SystemTime, cap: u64, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut proxies: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(meta) = entry.metadata() else { continue };
        let used = meta.modified().unwrap_or(now);
        let stale = now.duration_since(used).unwrap_or_default() > max_age;
        if name.ends_with(".failed") {
            if stale {
                let _ = std::fs::remove_file(&path);
            }
        } else if name.ends_with(".mp4") && !name.ends_with(".part.mp4") {
            if keep.contains(&path) {
                continue;
            }
            if stale {
                let _ = std::fs::remove_file(&path);
            } else {
                proxies.push((path, meta.len(), used));
            }
        }
    }
    // Referenced files count towards the total but are never candidates.
    let pinned: u64 = keep.iter().filter_map(|p| std::fs::metadata(p).ok()).filter(|m| m.is_file()).map(|m| m.len()).sum();
    let mut total = pinned + proxies.iter().map(|p| p.1).sum::<u64>();
    proxies.sort_by_key(|p| p.2);
    for (path, len, _) in proxies {
        if total <= cap {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

// ---------- running ffmpeg ----------

/// Every ffmpeg we start joins one Windows job object that kills its members when the last
/// handle closes, which happens when Parallax exits, however it exits.
#[cfg(windows)]
mod job_object {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    fn create() -> Option<isize> {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32).ok()?;
            Some(job.0 as isize)
        }
    }

    /// Best effort: a child that can't join the job is still killed on cancel.
    pub fn assign(child: &std::process::Child) {
        static JOB: OnceLock<Option<isize>> = OnceLock::new();
        if let Some(job) = *JOB.get_or_init(create) {
            let _ = unsafe { AssignProcessToJobObject(HANDLE(job as *mut c_void), HANDLE(child.as_raw_handle())) };
        }
    }
}

enum Run {
    Done,
    Failed(String),
    Cancelled,
}

/// Keeps the tail of a pipe (ffmpeg's error text) while always draining it.
fn drain_tail(mut pipe: impl Read) -> String {
    let (mut tail, mut buf) = (Vec::new(), [0u8; 2048]);
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 4096 {
            tail.drain(..tail.len() - 4096);
        }
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}

fn run_ffmpeg(args: &[OsString], cancel: &AtomicBool) -> Run {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, ENCODE_FLAGS);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Run::Failed(format!("couldn't start ffmpeg: {e}")),
    };
    #[cfg(windows)]
    job_object::assign(&child);
    let stderr = child.stderr.take().map(|pipe| std::thread::spawn(move || drain_tail(pipe)));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if cancel.load(Ordering::Relaxed) => {
                let _ = child.kill();
                let _ = child.wait();
                return Run::Cancelled;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Run::Failed(e.to_string()),
        }
    };
    let text = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if status.success() {
        Run::Done
    } else {
        Run::Failed(text)
    }
}

/// A finished file is only published if it is what the plan said: one video stream, no audio,
/// the expected size, and (within two frames, at least 0.35 s) the source's video duration.
fn validate(path: &Path, expect: (u32, u32), source_duration: f64, fps: f64) -> Result<(), String> {
    let json: Value = serde_json::from_str(&ffprobe_json(path).ok_or("the proxy can't be read")?).map_err(|e| e.to_string())?;
    let streams = json["streams"].as_array().ok_or("no streams")?;
    let count = |kind: &str| streams.iter().filter(|s| s["codec_type"] == kind).count();
    if count("video") != 1 || count("audio") != 0 {
        return Err("unexpected streams".into());
    }
    let v = streams.iter().find(|s| s["codec_type"] == "video").ok_or("no video")?;
    let got = (v["width"].as_u64().unwrap_or(0) as u32, v["height"].as_u64().unwrap_or(0) as u32);
    if got != expect {
        return Err(format!("size {}x{}, expected {}x{}", got.0, got.1, expect.0, expect.1));
    }
    let duration = number(&json["format"]["duration"]).ok_or("no duration")?;
    let tolerance = (2.0 / fps.max(1.0)).max(0.35);
    if (duration - source_duration).abs() > tolerance {
        return Err(format!("duration {duration:.2}s, source {source_duration:.2}s"));
    }
    Ok(())
}

fn part_path(final_path: &Path) -> PathBuf {
    final_path.with_extension("part.mp4")
}

/// What became of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every output exists, in member order.
    Ready(Vec<PathBuf>),
    /// The original already suits the display.
    Skipped,
    Failed(String),
    Cancelled,
}

/// Runs `job` to completion on this thread. `started` fires once real work (an encode or a
/// remux, not a skip) begins. Cancelling kills ffmpeg and removes the partial files.
pub fn execute(dir: &Path, job: &Job, cancel: &AtomicBool, started: &dyn Fn()) -> Outcome {
    let Some(info) = probe(&job.src) else { return Outcome::Failed("the video can't be probed".into()) };
    let file_len = std::fs::metadata(&job.src).map_or(0, |m| m.len());
    let action = decide(&info, file_len, &job.spec, job.fit);
    if action == ProxyAction::Skip {
        return Outcome::Skipped;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return Outcome::Failed("the proxy folder can't be created".into());
    }
    started();
    let finals = job.outputs(dir);
    let parts: Vec<PathBuf> = finals.iter().map(|f| part_path(f)).collect();
    let cleanup = || {
        for part in &parts {
            let _ = std::fs::remove_file(part);
        }
    };
    let (expect, fps): (Vec<(u32, u32)>, f64) = match &action {
        ProxyAction::Transcode(plan) => (plan.outputs.iter().map(|o| (o.width, o.height)).collect(), plan.fps),
        _ => (vec![(info.coded_width, info.coded_height)], info.fps),
    };
    let encoders: Vec<Option<Encoder>> = match action {
        ProxyAction::Remux => vec![None],
        _ => working_encoders().iter().copied().map(Some).collect(),
    };
    let mut last = String::from("no H.264 encoder is available");
    for enc in encoders {
        if cancel.load(Ordering::Relaxed) {
            cleanup();
            return Outcome::Cancelled;
        }
        let args = encode_args(&job.src, &info, &job.spec, job.fit, &action, enc, &parts);
        match run_ffmpeg(&args, cancel) {
            Run::Cancelled => {
                cleanup();
                return Outcome::Cancelled;
            }
            Run::Failed(text) => {
                cleanup();
                last = format!("{}: {text}", enc.map_or("copy", Encoder::name));
                continue;
            }
            Run::Done => {}
        }
        let checked = parts.iter().zip(&expect).try_for_each(|(p, e)| validate(p, *e, info.duration, fps));
        match checked {
            Ok(()) => {
                for (part, done) in parts.iter().zip(&finals) {
                    if let Err(e) = std::fs::rename(part, done) {
                        cleanup();
                        return Outcome::Failed(e.to_string());
                    }
                }
                return Outcome::Ready(finals);
            }
            Err(why) => {
                cleanup();
                last = format!("{}: {why}", enc.map_or("copy", Encoder::name));
            }
        }
    }
    // Remember the failure so a restart doesn't retry forever.
    let _ = std::fs::write(dir.join(format!("{}.failed", job.key)), &last);
    Outcome::Failed(last)
}

// ---------- the queue ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Real work started.
    Optimizing,
    Finished(Outcome),
}

type Report = dyn Fn(&Job, Event) + Send + Sync;

struct Running {
    target: String,
    key: String,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct Queue {
    /// Newest last: the worker takes the most recent apply first.
    jobs: Vec<Job>,
    running: Option<Running>,
}

struct Shared {
    dir: PathBuf,
    queue: Mutex<Queue>,
    wake: Condvar,
}

/// The serialized background worker: one encode at a time, newest request first.
#[derive(Clone)]
pub struct Proxies(Arc<Shared>);

impl Proxies {
    /// Sweeps partial files an earlier run left behind and starts the worker thread.
    pub fn start(dir: PathBuf, report: impl Fn(&Job, Event) + Send + Sync + 'static) -> Self {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part.mp4")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let shared = Arc::new(Shared { dir, queue: Mutex::default(), wake: Condvar::new() });
        let worker = shared.clone();
        let report: Arc<Report> = Arc::new(report);
        let spawned = std::thread::Builder::new().name("parallax-proxy".into()).spawn(move || work(&worker, report.as_ref()));
        if let Err(e) = spawned {
            crate::logging::log(&format!("Could not start the video optimizer: {e}"));
        }
        Proxies(shared)
    }

    pub fn dir(&self) -> &Path {
        &self.0.dir
    }

    /// Queues `job`, replacing anything older for the same target. Returns false when that
    /// exact job is already queued or running.
    pub fn enqueue(&self, job: Job) -> bool {
        let mut q = self.0.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.running.as_ref().is_some_and(|r| r.target == job.target && r.key == job.key) || q.jobs.iter().any(|j| j.target == job.target && j.key == job.key) {
            return false;
        }
        q.jobs.retain(|j| j.target != job.target);
        if let Some(r) = q.running.as_ref().filter(|r| r.target == job.target) {
            r.cancel.store(true, Ordering::Relaxed);
        }
        q.jobs.push(job);
        self.0.wake.notify_one();
        true
    }

    /// Drops `target`'s queued job and stops its running one.
    pub fn cancel(&self, target: &str) {
        let mut q = self.0.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.jobs.retain(|j| j.target != target);
        if let Some(r) = q.running.as_ref().filter(|r| r.target == target) {
            r.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn cancel_all(&self) {
        let mut q = self.0.queue.lock().unwrap_or_else(|p| p.into_inner());
        q.jobs.clear();
        if let Some(r) = q.running.as_ref() {
            r.cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn work(shared: &Shared, report: &Report) {
    loop {
        let (job, cancel) = {
            let mut q = shared.queue.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if let Some(job) = q.jobs.pop() {
                    let cancel = Arc::new(AtomicBool::new(false));
                    q.running = Some(Running { target: job.target.clone(), key: job.key.clone(), cancel: cancel.clone() });
                    break (job, cancel);
                }
                q = shared.wake.wait(q).unwrap_or_else(|p| p.into_inner());
            }
        };
        let outcome = execute(&shared.dir, &job, &cancel, &|| report(&job, Event::Optimizing));
        shared.queue.lock().unwrap_or_else(|p| p.into_inner()).running = None;
        report(&job, Event::Finished(outcome));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> VideoInfo {
        VideoInfo {
            stream_index: 0,
            width: 3840,
            height: 2160,
            coded_width: 3840,
            coded_height: 2160,
            codec: "h264".into(),
            pix_fmt: "yuv420p".into(),
            color_transfer: "bt709".into(),
            fps: 60.0,
            duration: 11.75,
            bit_rate: Some(20_000_000),
            has_audio: true,
            has_b_frames: false,
            faststart: Some(true),
        }
    }

    fn single(w: u32, h: u32) -> TargetSpec {
        TargetSpec::Single { width: w, height: h }
    }

    const fn r(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect { x, y, width, height }
    }

    fn with(f: impl FnOnce(&mut VideoInfo)) -> VideoInfo {
        let mut i = info();
        f(&mut i);
        i
    }

    // ----- sizing -----

    #[test]
    fn sizes_landscape_sources_for_each_fit() {
        let i = info();
        // 4K on 1080p: half scale, 1080 bucket, same aspect.
        assert_eq!(single_size(&i, (1920, 1080), Fit::Cover), (1920, 1080));
        assert_eq!(single_size(&i, (1920, 1080), Fit::Contain), (1920, 1080));
        assert_eq!(single_size(&i, (1920, 1080), Fit::Fill), (1920, 1080));
        // 4K on a 1440p display, and on a 4K one: never above the source.
        assert_eq!(single_size(&i, (2560, 1440), Fit::Cover), (2560, 1440));
        assert_eq!(single_size(&i, (3840, 2160), Fit::Cover), (3840, 2160));
        assert_eq!(single_size(&i, (7680, 4320), Fit::Cover), (3840, 2160));
        // 4K on a smaller-than-720p display rounds up to the 720 bucket.
        assert_eq!(single_size(&i, (1280, 600), Fit::Cover), (1280, 720));
        // Cover needs the larger axis, contain the smaller: a 21:9 display shows 16:9 differently.
        assert_eq!(single_size(&i, (3440, 1440), Fit::Cover), (3840, 2160), "cover is width-bound: 90% of 2160 rounds up to the 2160 bucket");
        assert_eq!(single_size(&i, (3440, 1440), Fit::Contain), (2560, 1440));
        // Fill stretches, so it needs the larger of the two axes.
        assert_eq!(single_size(&i, (3440, 1440), Fit::Fill), (3840, 2160));
    }

    #[test]
    fn sizes_portrait_sources_and_displays() {
        let portrait = with(|i| (i.width, i.height, i.coded_width, i.coded_height) = (1080, 1920, 1080, 1920));
        // A portrait clip on a landscape display covers by width, which needs no downscale.
        assert_eq!(single_size(&portrait, (1920, 1080), Fit::Cover), (1080, 1920));
        // Contain on landscape needs only 1080 rows' worth of the clip.
        assert_eq!(single_size(&portrait, (1920, 1080), Fit::Contain), (608, 1080));
        // The same clip on a portrait display.
        assert_eq!(single_size(&portrait, (1080, 1920), Fit::Cover), (1080, 1920));
        assert_eq!(single_size(&portrait, (720, 1280), Fit::Cover), (810, 1440));
        // A landscape clip on a portrait display: cover is height-bound.
        assert_eq!(single_size(&info(), (1080, 1920), Fit::Cover), (3840, 2160));
        assert_eq!(single_size(&info(), (1080, 1920), Fit::Contain), (1280, 720));
    }

    #[test]
    fn sizes_are_even_and_never_upscale() {
        let odd = with(|i| (i.width, i.height) = (1366, 768));
        let (w, h) = single_size(&odd, (1920, 1080), Fit::Cover);
        assert_eq!((w % 2, h % 2), (0, 0));
        assert_eq!((w, h), (1366, 768), "a small source is never enlarged");
        assert_eq!(single_size(&with(|i| (i.width, i.height) = (100, 100)), (50, 50), Fit::Cover), (100, 100));
    }

    #[test]
    fn budget_scales_with_pixels_and_rate_within_bounds() {
        assert_eq!(bitrate_budget(1920, 1080, 60.0), 8_000_000);
        assert_eq!(bitrate_budget(3840, 2160, 60.0), 24_000_000, "capped");
        assert_eq!(bitrate_budget(1920, 1080, 30.0), 4_000_000);
        assert_eq!(bitrate_budget(1280, 720, 24.0), 3_000_000, "floored");
        assert_eq!(bitrate_budget(2560, 1440, 60.0), 14_222_222);
    }

    // ----- the trigger table -----

    #[test]
    fn four_k_on_full_hd_transcodes_to_display_size() {
        match decide(&info(), 50_000_000, &single(1920, 1080), Fit::Cover) {
            ProxyAction::Transcode(plan) => {
                assert_eq!(plan.outputs, [Output { width: 1920, height: 1080, bitrate: 8_000_000 }]);
                assert_eq!((plan.fps, plan.cap_fps), (60.0, false));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn suitable_h264_remuxes_only_when_audio_or_tail_moov_gets_in_the_way() {
        let hd = |f: fn(&mut VideoInfo)| decide(&with(|i| {
            (i.width, i.height, i.coded_width, i.coded_height, i.bit_rate) = (1920, 1080, 1920, 1080, Some(8_000_000));
            f(i);
        }), 10_000_000, &single(1920, 1080), Fit::Cover);
        assert_eq!(hd(|i| i.has_audio = true), ProxyAction::Remux);
        assert_eq!(hd(|i| (i.has_audio, i.faststart) = (false, Some(false))), ProxyAction::Remux);
        assert_eq!(hd(|i| (i.has_audio, i.faststart) = (false, Some(true))), ProxyAction::Skip);
        assert_eq!(hd(|i| (i.has_audio, i.faststart) = (false, None)), ProxyAction::Skip);
        // VP9 can't go into an MP4 by copy: leave it alone.
        assert_eq!(hd(|i| (i.codec, i.has_audio) = ("vp9".into(), true)), ProxyAction::Skip);
        // B-frames with an audio track: edit lists make a copy unreliable.
        assert!(matches!(hd(|i| (i.has_b_frames, i.has_audio) = (true, true)), ProxyAction::Transcode(_)));
        assert_eq!(hd(|i| (i.has_b_frames, i.has_audio) = (true, false)), ProxyAction::Skip);
    }

    #[test]
    fn heavy_odd_or_fast_sources_transcode() {
        let at = |f: fn(&mut VideoInfo)| decide(&with(|i| {
            (i.width, i.height, i.coded_width, i.coded_height, i.bit_rate, i.has_audio) = (1920, 1080, 1920, 1080, Some(8_000_000), false);
            f(i);
        }), 10_000_000, &single(1920, 1080), Fit::Cover);
        assert_eq!(at(|_| {}), ProxyAction::Skip);
        assert!(matches!(at(|i| i.bit_rate = Some(12_100_000)), ProxyAction::Transcode(_)), "over 1.5x the budget");
        assert_eq!(at(|i| i.bit_rate = Some(12_000_000)), ProxyAction::Skip, "exactly 1.5x is fine");
        assert!(matches!(at(|i| i.codec = "hevc".into()), ProxyAction::Transcode(_)));
        assert!(matches!(at(|i| i.codec = "av1".into()), ProxyAction::Transcode(_)));
        match at(|i| i.fps = 120.0) {
            ProxyAction::Transcode(p) => assert_eq!((p.fps, p.cap_fps), (60.0, true)),
            other => panic!("{other:?}"),
        }
        // 60.5 is still 60 (NTSC-ish rounding), not a cap.
        assert_eq!(at(|i| i.fps = 60.4), ProxyAction::Skip);
        // A 1440p clip on a 1080p display keeps 75% of its pixels per axis: below the 0.85 bar.
        let big = with(|i| (i.width, i.height, i.coded_width, i.coded_height) = (2560, 1440, 2560, 1440));
        assert!(matches!(decide(&big, 10_000_000, &single(1920, 1080), Fit::Cover), ProxyAction::Transcode(_)));
        // 30 fps is preserved, not raised.
        match decide(&with(|i| i.fps = 29.97), 10_000_000, &single(1920, 1080), Fit::Cover) {
            ProxyAction::Transcode(p) => assert_eq!((p.fps, p.cap_fps), (29.97, false)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_missing_bit_rate_is_estimated_from_the_file_size() {
        let hd = with(|i| (i.width, i.height, i.coded_width, i.coded_height, i.bit_rate, i.has_audio, i.duration) = (1920, 1080, 1920, 1080, None, false, 10.0));
        assert_eq!(decide(&hd, 10_000_000, &single(1920, 1080), Fit::Cover), ProxyAction::Skip); // 8 Mbps
        assert!(matches!(decide(&hd, 20_000_000, &single(1920, 1080), Fit::Cover), ProxyAction::Transcode(_))); // 16 Mbps
    }

    #[test]
    fn hdr_and_high_bit_depth_are_left_alone() {
        for fmt in ["yuv420p10le", "yuv420p10be", "p010le", "yuv444p12le", "yuv420p16le"] {
            assert!(is_hdr_or_high_bitdepth(&with(|i| i.pix_fmt = fmt.into())), "{fmt}");
        }
        for tc in ["smpte2084", "arib-std-b67"] {
            assert!(is_hdr_or_high_bitdepth(&with(|i| i.color_transfer = tc.into())), "{tc}");
        }
        assert!(!is_hdr_or_high_bitdepth(&info()));
        assert!(!is_hdr_or_high_bitdepth(&with(|i| i.pix_fmt = "yuvj420p".into())));
        let hdr = with(|i| i.pix_fmt = "yuv420p10le".into());
        assert_eq!(decide(&hdr, 1, &single(1920, 1080), Fit::Cover), ProxyAction::Skip);
        let span = TargetSpec::span(r(0, 0, 3840, 1080), &[r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)]);
        assert_eq!(decide(&hdr, 1, &span, Fit::Cover), ProxyAction::Skip);
    }

    #[test]
    fn spans_always_transcode_one_output_per_member() {
        let spec = TargetSpec::span(r(-1920, -60, 3840, 1200), &[r(-1920, -60, 1920, 1200), r(0, 0, 1920, 1080)]);
        match decide(&with(|i| i.has_audio = false), 1, &spec, Fit::Cover) {
            ProxyAction::Transcode(p) => {
                assert_eq!(p.outputs.iter().map(|o| (o.width, o.height)).collect::<Vec<_>>(), [(1920, 1200), (1920, 1080)]);
                assert_eq!(p.outputs[0].bitrate, bitrate_budget(1920, 1200, 60.0));
            }
            other => panic!("{other:?}"),
        }
    }

    // ----- the filter graph -----

    #[test]
    fn span_filter_cuts_each_member_from_the_union_on_a_negative_origin() {
        // Union (-1920,-60) 3840x1200; members relative to it: (0,0) 1920x1200 and (1920,60) 1920x1080.
        let spec = TargetSpec::span(r(-1920, -60, 3840, 1200), &[r(-1920, -60, 1920, 1200), r(0, 0, 1920, 1080)]);
        let TargetSpec::Span { union, members } = &spec else { unreachable!() };
        assert_eq!(*union, (3840, 1200));
        assert_eq!(members, &[r(0, 0, 1920, 1200), r(1920, 60, 1920, 1080)]);
        // 4K cover: scale 1.0 -> 3840x2160 centred on the 3840x1200 union, so 960 rows crop away.
        let f = span_filter(&info(), *union, members, Fit::Cover, false);
        assert_eq!(f, "[0:0]scale=3840:2160:flags=lanczos,setsar=1,crop=3840:1200:0:480,format=yuv420p,split=2[u0][u1];[u0]crop=1920:1200:0:0[o0];[u1]crop=1920:1080:1920:60[o1]");
        // Contain pads the bands in the matte colour; the fps cap goes in before cutting.
        let f = span_filter(&info(), *union, members, Fit::Contain, true);
        assert_eq!(f, "[0:0]scale=2134:1200:flags=lanczos,setsar=1,fps=60,pad=3840:1200:852:0:color=0x0e1013,format=yuv420p,split=2[u0][u1];[u0]crop=1920:1200:0:0[o0];[u1]crop=1920:1080:1920:60[o1]");
        // Fill stretches to the union exactly: no crop, no pad.
        let f = span_filter(&info(), *union, members, Fit::Fill, false);
        assert!(f.starts_with("[0:0]scale=3840:1200:flags=lanczos,setsar=1,format=yuv420p,split=2"), "{f}");
    }

    #[test]
    fn the_command_line_is_silent_faststart_closed_gop_and_maps_every_output() {
        let outs: Vec<PathBuf> = vec!["a.part.mp4".into(), "b.part.mp4".into()];
        let spec = TargetSpec::span(r(0, 0, 3840, 1080), &[r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)]);
        let action = decide(&info(), 1, &spec, Fit::Cover);
        let args: Vec<String> = encode_args(Path::new("in.mp4"), &info(), &spec, Fit::Cover, &action, Some(Encoder::X264), &outs).iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let line = args.join(" ");
        assert!(line.starts_with("-hide_banner -v error -y -nostdin -i in.mp4 -filter_complex "), "{line}");
        assert_eq!(args.iter().filter(|a| *a == "-an").count(), 2);
        for needle in ["-map [o0]", "-map [o1]", "-sn", "-dn", "-map_metadata -1", "-c:v libx264", "-preset veryfast -crf 22 -threads 2", "-profile:v high", "-bf 0", "-g 120", "-pix_fmt yuv420p", "-movflags +faststart a.part.mp4", "-movflags +faststart b.part.mp4"] {
            assert!(line.contains(needle), "{needle} in {line}");
        }
        let one = TargetSpec::Single { width: 1920, height: 1080 };
        let action = decide(&info(), 1, &one, Fit::Cover);
        let line = encode_args(Path::new("in.mp4"), &info(), &one, Fit::Cover, &action, Some(Encoder::Nvenc), &outs[..1]).iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        assert!(line.contains("-map 0:0 -an -sn -dn -map_metadata -1 -vf scale=1920:1080:flags=lanczos,setsar=1 -c:v h264_nvenc"), "{line}");
        let remux = encode_args(Path::new("in.mp4"), &info(), &one, Fit::Cover, &ProxyAction::Remux, None, &outs[..1]).iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        assert!(remux.ends_with("-map 0:0 -an -sn -dn -map_metadata -1 -c:v copy -movflags +faststart a.part.mp4"), "{remux}");
    }

    // ----- probing -----

    #[test]
    fn parses_probe_json_with_rotation_aspect_and_audio() {
        let json = r#"{"streams":[
          {"index":0,"codec_type":"video","codec_name":"mjpeg","width":300,"height":300,"disposition":{"attached_pic":1}},
          {"index":1,"codec_type":"video","codec_name":"h264","width":1080,"height":1920,"pix_fmt":"yuv420p","color_transfer":"bt709",
           "avg_frame_rate":"30000/1001","r_frame_rate":"30/1","duration":"11.750000","bit_rate":"14000000","has_b_frames":2,"sample_aspect_ratio":"1:1",
           "side_data_list":[{"side_data_type":"Display Matrix","rotation":-90}],"disposition":{"attached_pic":0}},
          {"index":2,"codec_type":"audio","codec_name":"aac","duration":"11.754"}],
          "format":{"duration":"11.754","bit_rate":"14100000"}}"#;
        let i = parse_info(json).unwrap();
        assert_eq!((i.stream_index, i.width, i.height, i.coded_width, i.coded_height), (1, 1920, 1080, 1080, 1920));
        assert_eq!((i.codec.as_str(), i.pix_fmt.as_str()), ("h264", "yuv420p"));
        assert!((i.fps - 29.97).abs() < 0.01 && (i.duration - 11.75).abs() < 1e-9);
        assert_eq!(i.bit_rate, Some(14_000_000));
        assert!(i.has_audio && i.has_b_frames);
        let anamorphic = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1440,"height":1080,"sample_aspect_ratio":"4:3","avg_frame_rate":"0/0","r_frame_rate":"25/1","duration":"2.0"}],"format":{}}"#;
        let a = parse_info(anamorphic).unwrap();
        assert_eq!((a.width, a.height, a.fps, a.has_audio, a.bit_rate), (1920, 1080, 25.0, false, None));
        assert!(parse_info("not json").is_none());
        assert!(parse_info(r#"{"streams":[{"index":0,"codec_type":"audio"}],"format":{}}"#).is_none());
    }

    fn mp4(boxes: &[(&[u8; 4], u64, bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, size, extended) in boxes {
            if *extended {
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(*kind);
                out.extend_from_slice(&size.to_be_bytes());
                out.resize(out.len() + (*size as usize - 16), 0);
            } else {
                out.extend_from_slice(&(*size as u32).to_be_bytes());
                out.extend_from_slice(*kind);
                out.resize(out.len() + (*size as usize - 8), 0);
            }
        }
        out
    }

    fn scan(bytes: Vec<u8>) -> Option<bool> {
        let len = bytes.len() as u64;
        faststart_of(&mut std::io::Cursor::new(bytes), len)
    }

    #[test]
    fn reads_atom_order_to_tell_faststart_from_tail_moov() {
        assert_eq!(scan(mp4(&[(b"ftyp", 24, false), (b"free", 16, false), (b"moov", 100, false), (b"mdat", 500, false)])), Some(true));
        assert_eq!(scan(mp4(&[(b"ftyp", 24, false), (b"mdat", 500, false), (b"moov", 100, false)])), Some(false));
        // A 64-bit extended-size mdat is skipped correctly on the way to a later moov.
        assert_eq!(scan(mp4(&[(b"ftyp", 24, false), (b"wide", 8, false), (b"skip", 40, false), (b"moov", 60, false)])), Some(true));
        assert_eq!(scan(mp4(&[(b"ftyp", 24, false), (b"free", 4096, true), (b"moov", 60, false), (b"mdat", 100, true)])), Some(true));
        assert_eq!(scan(mp4(&[(b"ftyp", 24, false), (b"mdat", 4096, true), (b"moov", 60, false)])), Some(false));
        // Not an MP4, truncated, or no media boxes at all.
        assert_eq!(scan(b"RIFF....AVI LIST".to_vec()), None);
        assert_eq!(scan(vec![0x1a, 0x45, 0xdf, 0xa3, 0x01, 0x00, 0x00, 0x00, 0, 0, 0, 0]), None);
        assert_eq!(scan(mp4(&[(b"ftyp", 24, false), (b"free", 16, false)])), None);
        assert_eq!(scan(vec![0, 0, 0]), None);
        assert_eq!(mp4_is_faststart(Path::new("does-not-exist.mp4")), None);
    }

    // ----- keys -----

    #[test]
    fn keys_are_stable_and_sensitive_to_everything_that_shapes_the_proxy() {
        let base = proxy_key("C:\\v\\a.mp4", 100, 5, &single(1920, 1080), Fit::Cover);
        assert_eq!(base, proxy_key("C:\\v\\a.mp4", 100, 5, &single(1920, 1080), Fit::Cover));
        assert_eq!(base.len(), 16);
        assert_eq!(base, "78630c62eaa8ff60", "keys must not drift between builds: update PROXY_VERSION deliberately");
        let span = TargetSpec::span(r(0, 0, 3840, 1080), &[r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)]);
        let variants = [
            proxy_key("C:\\v\\b.mp4", 100, 5, &single(1920, 1080), Fit::Cover),
            proxy_key("C:\\v\\a.mp4", 101, 5, &single(1920, 1080), Fit::Cover),
            proxy_key("C:\\v\\a.mp4", 100, 6, &single(1920, 1080), Fit::Cover),
            proxy_key("C:\\v\\a.mp4", 100, 5, &single(2560, 1440), Fit::Cover),
            proxy_key("C:\\v\\a.mp4", 100, 5, &single(1920, 1080), Fit::Contain),
            proxy_key("C:\\v\\a.mp4", 100, 5, &span, Fit::Cover),
            proxy_key("C:\\v\\a.mp4", 100, 5, &TargetSpec::span(r(0, 0, 3840, 1080), &[r(0, 0, 1920, 1080), r(1920, 0, 1920, 1000)]), Fit::Cover),
        ];
        for (i, v) in variants.iter().enumerate() {
            assert_ne!(*v, base, "variant {i}");
            assert!(variants[..i].iter().all(|o| o != v), "variant {i} collides");
        }
    }

    #[test]
    fn jobs_name_one_file_per_output_and_route_them_safely() {
        let dir = std::env::temp_dir().join(format!("parallax-proxy-job-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("clip.mp4");
        std::fs::write(&src, b"x").unwrap();
        let one = Job::new("D1", "local-1", &src, single(1920, 1080), Fit::Cover).unwrap();
        assert_eq!(one.routes(), [format!("px-{}", one.key)]);
        assert_eq!(one.outputs(&dir), [dir.join(format!("{}.mp4", one.key))]);
        let spec = TargetSpec::span(r(0, 0, 3840, 1080), &[r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080)]);
        let two = Job::new("span:a|b", "local-1", &src, spec, Fit::Cover).unwrap();
        assert_eq!(two.routes(), [format!("px-{}-0", two.key), format!("px-{}-1", two.key)]);
        assert!(two.routes().iter().all(|r| crate::library::is_safe_id(r)));
        assert!(two.ready(&dir).is_none() && !two.failed(&dir));
        let files = two.outputs(&dir);
        std::fs::write(&files[0], b"p").unwrap();
        assert!(two.ready(&dir).is_none(), "a span is ready only when every member is");
        std::fs::write(&files[1], b"p").unwrap();
        assert_eq!(two.ready(&dir), Some(files));
        assert!(Job::new("D1", "x", &dir.join("missing.mp4"), single(1, 1), Fit::Cover).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    // ----- cache -----

    #[test]
    fn pruning_keeps_referenced_files_and_drops_old_then_oldest_over_the_cap() {
        let dir = std::env::temp_dir().join(format!("parallax-proxy-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        let make = |name: &str, len: usize, age_days: f64| {
            let path = dir.join(name);
            std::fs::write(&path, vec![0u8; len]).unwrap();
            let when = now - Duration::from_secs_f64(age_days * 86_400.0);
            std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(when).unwrap();
            path
        };
        let (old, pinned_old) = (make("old.mp4", 10, 9.0), make("pinned-old.mp4", 10, 30.0));
        let (a, b, c) = (make("a.mp4", 400, 3.0), make("b.mp4", 400, 2.0), make("c.mp4", 400, 1.0));
        let part = make("x.part.mp4", 10, 40.0);
        let (old_failed, new_failed) = (make("old.failed", 1, 9.0), make("new.failed", 1, 1.0));
        let keep = HashSet::from([pinned_old.clone()]);
        // Cap fits two of the three recent files plus the pinned one.
        prune_with(&dir, &keep, now, 850, CACHE_MAX_AGE);
        assert!(!old.exists() && !old_failed.exists(), "stale files go regardless of the cap");
        assert!(pinned_old.exists(), "referenced files are never removed");
        assert!(!a.exists(), "least recently used goes first");
        assert!(b.exists() && c.exists() && new_failed.exists());
        assert!(part.exists(), "partial files belong to the worker, not the pruner");
        prune_with(&dir, &keep, now, 0, CACHE_MAX_AGE);
        assert!(!b.exists() && !c.exists() && pinned_old.exists());
        // touch() makes a file the most recently used.
        let t = make("t.mp4", 10, 6.0);
        touch(&t);
        assert!(std::fs::metadata(&t).unwrap().modified().unwrap() > now - Duration::from_secs(60));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_queue_runs_newest_first_dedupes_and_cancels() {
        let dir = std::env::temp_dir().join(format!("parallax-proxy-queue-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("clip.mp4");
        std::fs::write(&src, b"not a video").unwrap();
        let job = |target: &str, w: u32| Job::new(target, "local-1", &src, single(w, 1080), Fit::Cover).unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, Outcome)>::new()));
        let sink = seen.clone();
        // Hold the worker busy on a first job so the rest queue up behind it.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let hold = gate.clone();
        let proxies = Proxies::start(dir.join("cache"), move |j, e| {
            if let Event::Finished(outcome) = e {
                let (open, cv) = &*hold;
                let mut open = open.lock().unwrap();
                while !*open && j.target == "first" {
                    open = cv.wait(open).unwrap();
                }
                sink.lock().unwrap().push((j.target.clone(), outcome));
            }
        });
        assert!(proxies.enqueue(job("first", 1920)));
        std::thread::sleep(Duration::from_millis(300)); // the worker takes "first" and blocks reporting it
        assert!(proxies.enqueue(job("older", 1920)));
        assert!(!proxies.enqueue(job("older", 1920)), "an identical queued job is not queued twice");
        assert!(proxies.enqueue(job("newer", 1920)));
        assert!(proxies.enqueue(job("older", 2560)), "a newer request for a target replaces its queued one");
        proxies.cancel("newer");
        {
            let (open, cv) = &*gate;
            *open.lock().unwrap() = true;
            cv.notify_all();
        }
        let started = std::time::Instant::now();
        while seen.lock().unwrap().len() < 2 && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(200));
        let seen = seen.lock().unwrap();
        // The text file can't be probed (or ffprobe is missing): each job fails, in LIFO order, and "newer" never ran.
        assert_eq!(seen.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["first", "older"], "{seen:?}");
        assert!(seen.iter().all(|(_, o)| matches!(o, Outcome::Failed(_))));
        let _ = std::fs::remove_dir_all(dir);
    }

    // ----- ffmpeg-gated -----

    fn ffmpeg_ready() -> bool {
        let ok = tools_available();
        if !ok {
            eprintln!("skipped: ffmpeg/ffprobe not installed");
        }
        ok
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("parallax-proxy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ffmpeg(args: &[&str]) {
        let out = Command::new("ffmpeg").args(["-hide_banner", "-v", "error", "-y", "-nostdin"]).args(args).output().expect("ffmpeg runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn probe_streams(path: &Path) -> Value {
        serde_json::from_str(&ffprobe_json(path).expect("ffprobe")).unwrap()
    }

    #[test]
    fn four_k_source_with_a_long_audio_track_becomes_a_silent_faststart_display_sized_proxy() {
        if !ffmpeg_ready() {
            return;
        }
        let dir = scratch("4k");
        let src = dir.join("src.mp4");
        // 4K60 for 2 s plus a 3 s audio track (longer than the video), moov at the tail.
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=3840x2160:rate=60:duration=2", "-f", "lavfi", "-i", "sine=frequency=440:duration=3", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-c:a", "aac", src.to_str().unwrap()]);
        let before = std::fs::read(&src).unwrap();
        assert_eq!(mp4_is_faststart(&src), Some(false));
        let job = Job::new("D1", "local-1", &src, single(1920, 1080), Fit::Cover).unwrap();
        let cache = dir.join("cache");
        let started = std::sync::atomic::AtomicBool::new(false);
        let outcome = execute(&cache, &job, &AtomicBool::new(false), &|| started.store(true, Ordering::Relaxed));
        let Outcome::Ready(files) = outcome else { panic!("{outcome:?}") };
        assert!(started.load(Ordering::Relaxed));
        assert_eq!(files, job.outputs(&cache));
        let json = probe_streams(&files[0]);
        let streams = json["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 1, "silent: audio is dropped");
        assert_eq!((streams[0]["width"].as_u64(), streams[0]["height"].as_u64(), streams[0]["codec_name"].as_str()), (Some(1920), Some(1080), Some("h264")));
        assert_eq!(mp4_is_faststart(&files[0]), Some(true));
        let duration = number(&json["format"]["duration"]).unwrap();
        assert!((duration - 2.0).abs() < 0.35, "video duration, not the audio tail: {duration}");
        assert!(!cache.read_dir().unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".part.mp4")));
        assert_eq!(std::fs::read(&src).unwrap(), before, "the original is never modified");
        assert!(job.ready(&cache).is_some() && !job.failed(&cache));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn suitable_h264_with_audio_is_remuxed_without_re_encoding() {
        if !ffmpeg_ready() {
            return;
        }
        let dir = scratch("remux");
        let src = dir.join("src.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=2", "-f", "lavfi", "-i", "sine=duration=3", "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "3M", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "aac", src.to_str().unwrap()]);
        let job = Job::new("D1", "local-1", &src, single(1280, 720), Fit::Cover).unwrap();
        let Outcome::Ready(files) = execute(&dir.join("cache"), &job, &AtomicBool::new(false), &|| {}) else { panic!("expected a remux") };
        let json = probe_streams(&files[0]);
        assert_eq!(json["streams"].as_array().unwrap().len(), 1);
        assert_eq!(mp4_is_faststart(&files[0]), Some(true));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_span_splits_into_equal_length_member_files_in_one_run() {
        if !ffmpeg_ready() {
            return;
        }
        let dir = scratch("span");
        let src = dir.join("src.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=2", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", src.to_str().unwrap()]);
        // Two members at a negative origin, mixed heights, like a real desk.
        let spec = TargetSpec::span(r(-1920, -60, 3840, 1200), &[r(-1920, -60, 1920, 1200), r(0, 0, 1920, 1080)]);
        let job = Job::new("span:a|b", "local-1", &src, spec, Fit::Cover).unwrap();
        let cache = dir.join("cache");
        let Outcome::Ready(files) = execute(&cache, &job, &AtomicBool::new(false), &|| {}) else { panic!("expected two proxies") };
        assert_eq!(files.len(), 2);
        let infos: Vec<Value> = files.iter().map(|f| probe_streams(f)).collect();
        let sizes: Vec<(u64, u64)> = infos.iter().map(|j| (j["streams"][0]["width"].as_u64().unwrap(), j["streams"][0]["height"].as_u64().unwrap())).collect();
        assert_eq!(sizes, [(1920, 1200), (1920, 1080)]);
        let durations: Vec<f64> = infos.iter().map(|j| number(&j["format"]["duration"]).unwrap()).collect();
        assert!((durations[0] - durations[1]).abs() < 0.05, "{durations:?}");
        assert!(files.iter().all(|f| mp4_is_faststart(f) == Some(true)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelling_mid_encode_kills_ffmpeg_and_leaves_no_partial_file() {
        if !ffmpeg_ready() {
            return;
        }
        let dir = scratch("cancel");
        let src = dir.join("src.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=60", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", src.to_str().unwrap()]);
        let job = Job::new("D1", "local-1", &src, single(1280, 720), Fit::Cover).unwrap();
        let cache = dir.join("cache");
        let cancel = Arc::new(AtomicBool::new(false));
        let (flag, cache2, job2) = (cancel.clone(), cache.clone(), job.clone());
        let handle = std::thread::spawn(move || execute(&cache2, &job2, &flag, &|| {}));
        // Cancel once the encoder has really started writing.
        let begun = std::time::Instant::now();
        while !cache.read_dir().is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".part.mp4")))) && begun.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(handle.join().unwrap(), Outcome::Cancelled);
        assert!(cache.read_dir().unwrap().flatten().next().is_none(), "no .part, no proxy, no failure marker");
        assert!(job.ready(&cache).is_none() && !job.failed(&cache));
        let _ = std::fs::remove_dir_all(dir);
    }
}
