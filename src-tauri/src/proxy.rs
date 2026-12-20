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
use std::time::{Duration, Instant, SystemTime};

/// Part of every key: bump it to invalidate all proxies and `.failed` markers.
pub const PROXY_VERSION: u32 = 2;
const BUCKETS: [u32; 4] = [720, 1080, 1440, 2160];
/// Proxies are kept at most this large in total (least recently used go first)...
const CACHE_CAP: u64 = 1536 * 1024 * 1024;
/// ...and unreferenced ones are dropped after this long unused.
const CACHE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A proxy touched this recently is never evicted for size: it was just made or just chosen,
/// and the window that will stream it may not be registered yet.
const CACHE_GRACE: Duration = Duration::from_secs(10 * 60);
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
    /// Rotation metadata in degrees (normalised to `0..360`).
    pub rotation: i64,
    /// Sample aspect ratio (width / height, `1.0` for square pixels).
    pub sar: f64,
    pub codec: String,
    pub pix_fmt: String,
    pub color_transfer: String,
    pub fps: f64,
    /// Duration in seconds: the video stream's own when `duration_from_stream`, else the
    /// container's, which a longer audio track can stretch.
    pub duration: f64,
    pub duration_from_stream: bool,
    /// `bits_per_raw_sample`, when the stream reports it.
    pub bits_per_raw_sample: Option<u32>,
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

/// `HH:MM:SS.fff`, as in an MKV/WebM stream's `DURATION` tag.
fn parse_hms(s: &str) -> Option<f64> {
    let mut parts = s.trim().split(':');
    let (h, m, sec) = (parts.next()?.parse::<f64>().ok()?, parts.next()?.parse::<f64>().ok()?, parts.next()?.parse::<f64>().ok()?);
    parts.next().is_none().then_some(h * 3600.0 + m * 60.0 + sec).filter(|d| d.is_finite() && *d > 0.0)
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
    let stream_duration = number(&video["duration"]).filter(|d| *d > 0.0).or_else(|| video["tags"]["DURATION"].as_str().and_then(parse_hms));
    let (duration, duration_from_stream) = match stream_duration {
        Some(d) => (d, true),
        None => (number(&v["format"]["duration"]).filter(|d| *d > 0.0)?, false),
    };
    Some(VideoInfo {
        stream_index: video["index"].as_u64()? as u32,
        width: even(w),
        height: even(h),
        coded_width: cw,
        coded_height: ch,
        rotation,
        sar,
        codec: video["codec_name"].as_str().unwrap_or_default().to_owned(),
        pix_fmt: video["pix_fmt"].as_str().unwrap_or_default().to_owned(),
        color_transfer: video["color_transfer"].as_str().unwrap_or_default().to_owned(),
        fps,
        duration,
        duration_from_stream,
        bits_per_raw_sample: number(&video["bits_per_raw_sample"]).map(|b| b as u32).filter(|b| *b > 0),
        bit_rate: number(&video["bit_rate"]).or_else(|| number(&v["format"]["bit_rate"])).map(|b| b as u64).filter(|b| *b > 0),
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
        has_b_frames: video["has_b_frames"].as_u64().unwrap_or(0) > 0,
        faststart: None,
    })
}

/// A probe that hasn't answered by now is wedged (a corrupt or hostile file): it must never
/// hold up the single background worker.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs a short-lived `cmd` and returns its stdout when it succeeds. It is killed and reaped
/// when it outlives `timeout` or `cancel` is set; the answer is then `None`.
fn run_bounded(mut cmd: Command, cancel: &AtomicBool, timeout: Duration) -> Option<String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    #[cfg(windows)]
    job_object::assign(&child);
    // Drained concurrently, so a large answer can't fill the pipe and stall the child.
    let reader = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let bytes = reader.and_then(|t| t.join().ok()).unwrap_or_default();
    status.success().then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn ffprobe_json_bounded(path: &Path, cancel: &AtomicBool, timeout: Duration) -> Option<String> {
    let mut cmd = quiet("ffprobe");
    cmd.args(["-v", "error", "-show_streams", "-show_format", "-of", "json"]).arg(path);
    run_bounded(cmd, cancel, timeout)
}

fn ffprobe_json(path: &Path, cancel: &AtomicBool) -> Option<String> {
    ffprobe_json_bounded(path, cancel, PROBE_TIMEOUT)
}

/// Blocking (bounded by [`PROBE_TIMEOUT`] and `cancel`): probes `path` and checks its MP4 layout.
pub fn probe(path: &Path, cancel: &AtomicBool) -> Option<VideoInfo> {
    let mut info = parse_info(&ffprobe_json(path, cancel)?)?;
    info.faststart = mp4_is_faststart(path);
    Some(info)
}

static TOOLS: OnceLock<bool> = OnceLock::new();

/// Whether `ffmpeg` and `ffprobe` can run, checked once per session. The first call spawns
/// them, so keep it off any lock others wait on: warm it at startup ([`warm_tools`]).
pub fn tools_available() -> bool {
    *TOOLS.get_or_init(|| {
        let never = AtomicBool::new(false);
        ["ffmpeg", "ffprobe"].iter().all(|t| {
            let mut cmd = quiet(t);
            cmd.arg("-version");
            run_bounded(cmd, &never, PROBE_TIMEOUT).is_some()
        })
    })
}

/// The answer of [`tools_available`] if it has already been computed; never spawns anything.
pub fn tools_checked() -> Option<bool> {
    TOOLS.get().copied()
}

/// Runs the one-time tool check on this thread (call from a blocking task at startup).
pub fn warm_tools() {
    let _ = tools_available();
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

/// 10-, 12-, 14- and 16-bit video and HDR transfer curves: re-encoding to 8-bit would wash
/// them out. Either the pixel format or the stream's reported raw bit depth is enough.
pub fn is_hdr_or_high_bitdepth(info: &VideoInfo) -> bool {
    let fmt = info.pix_fmt.to_ascii_lowercase();
    ["10le", "10be", "p010", "12le", "12be", "14le", "14be", "16le", "16be"].iter().any(|t| fmt.contains(t))
        || info.bits_per_raw_sample.is_some_and(|b| b > 8)
        || matches!(info.color_transfer.as_str(), "smpte2084" | "arib-std-b67")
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

/// Display dimensions are even in 4:2:0; an odd one is padded by a single pixel.
pub fn even_up(v: u32) -> u32 {
    v + (v & 1)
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

/// Sources above this are capped to 60 fps (the margin only absorbs rate rounding).
const FPS_CAP_ABOVE: f64 = 60.01;

/// What a transcode of `info` for `spec` would produce.
pub fn transcode_plan(info: &VideoInfo, spec: &TargetSpec, fit: Fit) -> Plan {
    let cap_fps = info.fps > FPS_CAP_ABOVE;
    let fps = if cap_fps { 60.0 } else { info.fps };
    let outputs = match spec {
        TargetSpec::Single { width, height } => {
            let (w, h) = single_size(info, (*width, *height), fit);
            vec![Output { width: w, height: h, bitrate: bitrate_budget(w, h, fps) }]
        }
        TargetSpec::Span { members, .. } => members
            .iter()
            .map(|m| {
                let (w, h) = (even_up(m.width), even_up(m.height));
                Output { width: w, height: h, bitrate: bitrate_budget(w, h, fps) }
            })
            .collect(),
    };
    Plan { outputs, fps, cap_fps }
}

/// The trigger table. `file_len` backs up a missing bit rate.
pub fn decide(info: &VideoInfo, file_len: u64, spec: &TargetSpec, fit: Fit) -> ProxyAction {
    if is_hdr_or_high_bitdepth(info) {
        return ProxyAction::Skip;
    }
    let plan = transcode_plan(info, spec, fit);
    match spec {
        TargetSpec::Single { .. } => {
            let (h, budget) = (plan.outputs[0].height, plan.outputs[0].bitrate);
            let bit_rate = info.bit_rate.unwrap_or_else(|| (file_len as f64 * 8.0 / info.duration.max(0.001)) as u64);
            let scale = f64::from(h) / f64::from(info.height);
            let suits = scale >= 0.85 && matches!(info.codec.as_str(), "h264" | "vp9") && !plan.cap_fps && bit_rate as f64 <= budget as f64 * 1.5 && !(info.has_b_frames && info.has_audio);
            if !suits {
                ProxyAction::Transcode(plan)
            } else if !(info.has_audio || info.faststart == Some(false)) {
                ProxyAction::Skip
            } else if info.codec == "h264" {
                // A stream copy: `execute` falls back to a transcode if the copy doesn't take.
                ProxyAction::Remux
            } else {
                // Only H.264 can be copied into the silent faststart MP4: re-encode the rest.
                ProxyAction::Transcode(plan)
            }
        }
        TargetSpec::Span { .. } => ProxyAction::Transcode(plan),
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
/// colour), `split` once, and cut each member's rectangle. One decode feeds every output.
///
/// Everything up to the cut runs in full-chroma 4:4:4, centred to the pixel, so no offset
/// has to be even (4:2:0 would shift chroma by up to a pixel and refuse odd crops); each cut
/// is `exact=1`, padded by at most one pixel when a member is odd-sized (4:2:0 needs even
/// dimensions), and only then converted to 4:2:0.
pub fn span_filter(info: &VideoInfo, union: (u32, u32), members: &[Rect], fit: Fit, cap_fps: bool) -> String {
    let p = placement((info.width, info.height), union, fit);
    let (sw, sh) = (i64::from(even(f64::from(info.width) * p.sx)), i64::from(even(f64::from(info.height) * p.sy)));
    let (uw, uh) = (i64::from(union.0), i64::from(union.1));
    let (ox, oy) = ((uw - sw).div_euclid(2), (uh - sh).div_euclid(2));
    let (ix0, iy0, ix1, iy1) = (ox.max(0), oy.max(0), (ox + sw).min(uw), (oy + sh).min(uh));
    let matte = format!("0x{:02x}{:02x}{:02x}", MATTE[0], MATTE[1], MATTE[2]);
    let mut chain = format!("[0:{}]scale={sw}:{sh}:flags=lanczos,setsar=1{},format=yuv444p", info.stream_index, scale_flags(cap_fps));
    if (ix0 - ox, iy0 - oy, ix1 - ix0, iy1 - iy0) != (0, 0, sw, sh) {
        chain.push_str(&format!(",crop={}:{}:{}:{}:exact=1", ix1 - ix0, iy1 - iy0, ix0 - ox, iy0 - oy));
    }
    if (ix1 - ix0, iy1 - iy0) != (uw, uh) {
        chain.push_str(&format!(",pad={uw}:{uh}:{ix0}:{iy0}:color={matte}"));
    }
    let cut = |input: String, i: usize, m: &Rect| {
        let (ew, eh) = (even_up(m.width), even_up(m.height));
        let pad = if (ew, eh) != (m.width, m.height) { format!(",pad={ew}:{eh}:0:0:color={matte}") } else { String::new() };
        format!("[{input}]crop={}:{}:{}:{}:exact=1{pad},format=yuv420p[o{i}]", m.width, m.height, m.x, m.y)
    };
    if members.len() == 1 {
        return format!("{chain}[u];{}", cut("u".into(), 0, &members[0]));
    }
    let labels: String = (0..members.len()).map(|i| format!("[u{i}]")).collect();
    let cuts: Vec<String> = members.iter().enumerate().map(|(i, m)| cut(format!("u{i}"), i, m)).collect();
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

/// The encoders that really work here, best first. Probed once per session with a bounded
/// 0.1 s synthetic clip so a hung or unusable hardware encoder can never wedge the worker.
fn working_encoders(cancel: &AtomicBool) -> Vec<Encoder> {
    static CHAIN: OnceLock<Vec<Encoder>> = OnceLock::new();
    if let Some(cached) = CHAIN.get() {
        return cached.clone();
    }
    let mut found = Vec::new();
    for e in Encoder::CHAIN {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let mut cmd = quiet("ffmpeg");
        cmd.args(["-hide_banner", "-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc=duration=0.1:size=640x360:rate=30", "-c:v", e.name(), "-pix_fmt", "yuv420p", "-f", "null", "-"]);
        if run_bounded(cmd, cancel, PROBE_TIMEOUT).is_some() {
            found.push(e);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let _ = CHAIN.set(found.clone());
    found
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
    let mut fresh = 0u64;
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
            } else if now.duration_since(used).unwrap_or_default() < CACHE_GRACE {
                // Counts towards the total but is never a candidate.
                fresh += meta.len();
            } else {
                proxies.push((path, meta.len(), used));
            }
        }
    }
    // Referenced files count towards the total but are never candidates.
    let pinned: u64 = keep.iter().filter_map(|p| std::fs::metadata(p).ok()).filter(|m| m.is_file()).map(|m| m.len()).sum();
    let mut total = pinned + fresh + proxies.iter().map(|p| p.1).sum::<u64>();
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
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    fn create() -> Option<isize> {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
            if configured.is_err() {
                // An unconfigured job would only leak its handle: release it.
                let _ = CloseHandle(job);
                return None;
            }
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
            Err(e) => {
                // Unknown state: never leave an encoder running or un-reaped.
                let _ = child.kill();
                let _ = child.wait();
                return Run::Failed(e.to_string());
            }
        }
    };
    let text = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if status.success() {
        Run::Done
    } else {
        Run::Failed(text)
    }
}

/// What an output must be to be published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// A transcode: exactly these coded dimensions, square pixels, upright.
    Encoded(u32, u32),
    /// A stream copy: the source's coded size and display geometry (rotation, pixel aspect).
    Copy,
}

/// A finished file is only published if it is what the plan said: one video stream, no audio,
/// the expected size and geometry, and a duration that matches the source's. When the source's
/// duration is its video stream's own, the proxy's must be within two frames (at least 0.35 s)
/// of it. A container duration may include a longer audio track, so then the proxy only has to
/// be non-trivial and no longer than the container plus that tolerance.
fn check_output(json: &str, expect: Expect, src: &VideoInfo, fps: f64) -> Result<(), String> {
    let raw: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let streams = raw["streams"].as_array().ok_or("no streams")?;
    let count = |kind: &str| streams.iter().filter(|s| s["codec_type"] == kind).count();
    if count("video") != 1 || count("audio") != 0 {
        return Err("unexpected streams".into());
    }
    let out = parse_info(json).ok_or("no usable video stream or duration")?;
    match expect {
        Expect::Encoded(w, h) => {
            if (out.coded_width, out.coded_height) != (w, h) {
                return Err(format!("size {}x{}, expected {w}x{h}", out.coded_width, out.coded_height));
            }
            if out.rotation != 0 || (out.sar - 1.0).abs() > 0.01 {
                return Err(format!("not square, upright pixels (rotation {}°, SAR {:.3})", out.rotation, out.sar));
            }
        }
        Expect::Copy => {
            if (out.coded_width, out.coded_height) != (src.coded_width, src.coded_height) {
                return Err(format!("size {}x{}, expected {}x{}", out.coded_width, out.coded_height, src.coded_width, src.coded_height));
            }
            if out.rotation != src.rotation || (out.sar - src.sar).abs() > 0.01 {
                return Err(format!("displays as rotation {}° / SAR {:.3}, source {}° / {:.3}", out.rotation, out.sar, src.rotation, src.sar));
            }
        }
    }
    let tolerance = (2.0 / fps.max(1.0)).max(0.35);
    let ok = if src.duration_from_stream { (out.duration - src.duration).abs() <= tolerance } else { out.duration > 0.1 && out.duration <= src.duration + tolerance };
    if ok {
        Ok(())
    } else {
        Err(format!("duration {:.2}s, source {:.2}s", out.duration, src.duration))
    }
}

fn validate(path: &Path, expect: Expect, src: &VideoInfo, fps: f64, cancel: &AtomicBool) -> Result<(), String> {
    check_output(&ffprobe_json(path, cancel).ok_or("the proxy can't be read")?, expect, src, fps)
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
    /// `ffmpeg`/`ffprobe` can't run here.
    Unavailable,
    Failed(String),
    Cancelled,
}

/// Moves finished parts to their final names, all or nothing: a final that already exists is a
/// complete proxy of the same key (finals only ever appear by rename) and is kept, never
/// overwritten (it may be streaming); if a rename fails, the outputs this run created are
/// removed so a partial span set is never exposed.
fn commit(parts: &[PathBuf], finals: &[PathBuf]) -> Result<(), String> {
    let mut created: Vec<&PathBuf> = Vec::new();
    for (part, done) in parts.iter().zip(finals) {
        if done.is_file() {
            let _ = std::fs::remove_file(part);
            continue;
        }
        if let Err(e) = std::fs::rename(part, done) {
            for made in created {
                let _ = std::fs::remove_file(made);
            }
            return Err(e.to_string());
        }
        created.push(done);
    }
    Ok(())
}

/// Runs `job` to completion on this thread. `started` fires once real work (an encode or a
/// remux, not a skip) begins. Cancelling kills ffmpeg and removes the partial files.
pub fn execute(dir: &Path, job: &Job, cancel: &AtomicBool, started: &dyn Fn()) -> Outcome {
    execute_with(dir, job, cancel, started, &run_ffmpeg)
}

/// [`execute`] with the way an ffmpeg attempt is run injected, so fallbacks are testable.
fn execute_with(dir: &Path, job: &Job, cancel: &AtomicBool, started: &dyn Fn(), run: &dyn Fn(&[OsString], &AtomicBool) -> Run) -> Outcome {
    // Another display may already have made exactly this proxy (same key): never redo it, and
    // never replace a file that is being streamed.
    if let Some(files) = job.ready(dir) {
        return Outcome::Ready(files);
    }
    if !tools_available() {
        return Outcome::Unavailable;
    }
    let Some(info) = probe(&job.src, cancel) else {
        return if cancel.load(Ordering::Relaxed) { Outcome::Cancelled } else { Outcome::Failed("the video can't be probed".into()) };
    };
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
    // Best first: a stream copy (without waiting on hardware encoder probes), then each
    // working encoder only if a transcode is actually needed.
    let transcode = match &action {
        ProxyAction::Transcode(plan) => plan.clone(),
        _ => transcode_plan(&info, &job.spec, job.fit),
    };
    let mut last = String::from("no H.264 encoder is available");
    let mut try_attempt = |attempt: ProxyAction, enc: Option<Encoder>| -> Option<Outcome> {
        if cancel.load(Ordering::Relaxed) {
            cleanup();
            return Some(Outcome::Cancelled);
        }
        let label = enc.map_or("copy", Encoder::name);
        let (expect, fps): (Vec<Expect>, f64) = match &attempt {
            ProxyAction::Transcode(plan) => (plan.outputs.iter().map(|o| Expect::Encoded(o.width, o.height)).collect(), plan.fps),
            _ => (vec![Expect::Copy], info.fps),
        };
        let args = encode_args(&job.src, &info, &job.spec, job.fit, &attempt, enc, &parts);
        match run(&args, cancel) {
            Run::Cancelled => {
                cleanup();
                return Some(Outcome::Cancelled);
            }
            Run::Failed(text) => {
                cleanup();
                last = format!("{label}: {text}");
                return None;
            }
            Run::Done => {}
        }
        // Stage every part and validate all of them before any becomes visible.
        let checked = parts.iter().zip(&expect).try_for_each(|(p, e)| validate(p, *e, &info, fps, cancel));
        if cancel.load(Ordering::Relaxed) {
            cleanup();
            return Some(Outcome::Cancelled);
        }
        match checked {
            Ok(()) => {
                if let Err(e) = commit(&parts, &finals) {
                    cleanup();
                    return Some(Outcome::Failed(e));
                }
                Some(Outcome::Ready(finals.clone()))
            }
            Err(why) => {
                cleanup();
                last = format!("{label}: {why}");
                None
            }
        }
    };
    if action == ProxyAction::Remux {
        if let Some(outcome) = try_attempt(ProxyAction::Remux, None) {
            return outcome;
        }
    }
    let encoders = working_encoders(cancel);
    if cancel.load(Ordering::Relaxed) {
        cleanup();
        return Outcome::Cancelled;
    }
    for enc in encoders {
        if let Some(outcome) = try_attempt(ProxyAction::Transcode(transcode.clone()), Some(enc)) {
            return outcome;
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
    /// exact job is already queued or running (and not being cancelled).
    pub fn enqueue(&self, job: Job) -> bool {
        let mut q = self.0.queue.lock().unwrap_or_else(|p| p.into_inner());
        // A running job that is being cancelled doesn't count: its replacement must queue.
        let running = q.running.as_ref().is_some_and(|r| r.target == job.target && r.key == job.key && !r.cancel.load(Ordering::Relaxed));
        if running || q.jobs.iter().any(|j| j.target == job.target && j.key == job.key) {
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
            rotation: 0,
            sar: 1.0,
            codec: "h264".into(),
            pix_fmt: "yuv420p".into(),
            color_transfer: "bt709".into(),
            fps: 60.0,
            duration: 11.75,
            duration_from_stream: true,
            bits_per_raw_sample: None,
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
        // VP9 can't go into the silent MP4 by copy: with audio to drop it is re-encoded...
        assert!(matches!(hd(|i| (i.codec, i.has_audio) = ("vp9".into(), true)), ProxyAction::Transcode(_)));
        assert!(matches!(hd(|i| (i.codec, i.faststart, i.has_audio) = ("vp9".into(), Some(false), false)), ProxyAction::Transcode(_)));
        // ...and with nothing in the way it plays as it is.
        assert_eq!(hd(|i| (i.codec, i.has_audio) = ("vp9".into(), false)), ProxyAction::Skip);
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
        // Exactly 60 (and NTSC 59.94) is not a cap; anything visibly above it is.
        assert_eq!(at(|i| i.fps = 60.0), ProxyAction::Skip);
        assert_eq!(at(|i| i.fps = 59.94), ProxyAction::Skip);
        assert_eq!(at(|i| i.fps = 60.01), ProxyAction::Skip, "rate rounding noise");
        for action in [at(|i| i.fps = 60.02), at(|i| i.fps = 60.4), at(|i| i.fps = 60.5)] {
            match action {
                ProxyAction::Transcode(p) => assert_eq!((p.fps, p.cap_fps), (60.0, true)),
                other => panic!("{other:?}"),
            }
        }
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
        for fmt in ["yuv420p14le", "yuv444p14be", "gray12le"] {
            assert!(is_hdr_or_high_bitdepth(&with(|i| i.pix_fmt = fmt.into())), "{fmt}");
        }
        // The stream's reported bit depth counts even when the pixel format name doesn't say.
        assert!(is_hdr_or_high_bitdepth(&with(|i| i.bits_per_raw_sample = Some(10))));
        assert!(!is_hdr_or_high_bitdepth(&with(|i| i.bits_per_raw_sample = Some(8))));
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

    #[test]
    fn spans_with_odd_member_sizes_pad_each_output_to_even() {
        let spec = TargetSpec::span(r(-1921, -61, 3841, 1201), &[r(-1921, -61, 1921, 1201), r(0, 0, 1920, 1080)]);
        match decide(&with(|i| i.has_audio = false), 1, &spec, Fit::Cover) {
            ProxyAction::Transcode(p) => assert_eq!(p.outputs.iter().map(|o| (o.width, o.height)).collect::<Vec<_>>(), [(1922, 1202), (1920, 1080)]),
            other => panic!("{other:?}"),
        }
        assert_eq!((even_up(1), even_up(2), even_up(1921)), (2, 2, 1922));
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
        assert_eq!(f, "[0:0]scale=3840:2160:flags=lanczos,setsar=1,format=yuv444p,crop=3840:1200:0:480:exact=1,split=2[u0][u1];[u0]crop=1920:1200:0:0:exact=1,format=yuv420p[o0];[u1]crop=1920:1080:1920:60:exact=1,format=yuv420p[o1]");
        // Contain pads the bands in the matte colour, centred to the pixel (a 4:4:4 offset
        // needn't be even); the fps cap goes in before cutting.
        let f = span_filter(&info(), *union, members, Fit::Contain, true);
        assert_eq!(f, "[0:0]scale=2134:1200:flags=lanczos,setsar=1,fps=60,format=yuv444p,pad=3840:1200:853:0:color=0x0e1013,split=2[u0][u1];[u0]crop=1920:1200:0:0:exact=1,format=yuv420p[o0];[u1]crop=1920:1080:1920:60:exact=1,format=yuv420p[o1]");
        // Fill stretches to the union exactly: no crop, no pad.
        let f = span_filter(&info(), *union, members, Fit::Fill, false);
        assert!(f.starts_with("[0:0]scale=3840:1200:flags=lanczos,setsar=1,format=yuv444p,split=2"), "{f}");
    }

    #[test]
    fn span_filter_handles_odd_and_negative_geometry_in_full_chroma() {
        // Union (-1921,-61) 3841x1201 with an odd-sized first member and an odd origin offset.
        let spec = TargetSpec::span(r(-1921, -61, 3841, 1201), &[r(-1921, -61, 1921, 1201), r(0, 0, 1920, 1080)]);
        let TargetSpec::Span { union, members } = &spec else { unreachable!() };
        assert_eq!((*union, members.as_slice()), ((3841, 1201), &[r(0, 0, 1921, 1201), r(1921, 61, 1920, 1080)][..]));
        for (fit, cap) in [(Fit::Cover, false), (Fit::Contain, true), (Fit::Fill, false)] {
            let f = span_filter(&info(), *union, members, fit, cap);
            // Chroma stays at full resolution until after every geometric step...
            let (geometry, cuts) = f.split_once(";").unwrap();
            assert!(geometry.contains(",format=yuv444p") && !geometry.contains("yuv420p"), "{f}");
            assert!(geometry.find("format=yuv444p") < geometry.find("split="), "{f}");
            // ...every cut is exact, an odd member is padded by one pixel, and only then 4:2:0.
            let cuts: Vec<&str> = cuts.split(';').collect();
            assert_eq!(cuts.len(), 2, "{f}");
            assert_eq!(cuts[0], "[u0]crop=1921:1201:0:0:exact=1,pad=1922:1202:0:0:color=0x0e1013,format=yuv420p[o0]", "{f}");
            assert_eq!(cuts[1], "[u1]crop=1920:1080:1921:61:exact=1,format=yuv420p[o1]", "{f}");
        }
        // Contain centres to the pixel, not to an even one: the 2136-wide picture sits in a
        // 3841-wide union at floor(1705 / 2) = 852; its 1202 rows are cropped to the 1201 available.
        let f = span_filter(&info(), *union, members, Fit::Contain, false);
        assert!(f.starts_with("[0:0]scale=2136:1202:flags=lanczos,setsar=1,format=yuv444p,crop=2136:1201:0:1:exact=1,pad=3841:1201:852:0:color=0x0e1013,split=2"), "{f}");
        // One member: the single-output graph has the same shape.
        let one = span_filter(&info(), (1921, 1081), &[r(0, 0, 1921, 1081)], Fit::Cover, false);
        assert!(one.contains("format=yuv444p") && one.contains("[u];[u]crop=1921:1081:0:0:exact=1,pad=1922:1082:0:0:color=0x0e1013,format=yuv420p[o0]"), "{one}");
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
        assert!(i.duration_from_stream && i.bits_per_raw_sample.is_none());
        assert_eq!((i.stream_index, i.width, i.height, i.coded_width, i.coded_height), (1, 1920, 1080, 1080, 1920));
        assert_eq!((i.codec.as_str(), i.pix_fmt.as_str()), ("h264", "yuv420p"));
        assert!((i.fps - 29.97).abs() < 0.01 && (i.duration - 11.75).abs() < 1e-9);
        assert_eq!(i.bit_rate, Some(14_000_000));
        assert!(i.has_audio && i.has_b_frames);
        let anamorphic = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1440,"height":1080,"sample_aspect_ratio":"4:3","avg_frame_rate":"0/0","r_frame_rate":"25/1","duration":"2.0"}],"format":{}}"#;
        let a = parse_info(anamorphic).unwrap();
        assert_eq!((a.width, a.height, a.fps, a.has_audio, a.bit_rate), (1920, 1080, 25.0, false, None));
        // No stream duration: the MKV/WebM tag, then (flagged) the container's, which audio can stretch.
        let tagged = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"vp9","width":640,"height":360,"bits_per_raw_sample":"10","tags":{"DURATION":"00:01:02.500000000"}}],"format":{"duration":"70.0"}}"#;
        let t = parse_info(tagged).unwrap();
        assert!(t.duration_from_stream && (t.duration - 62.5).abs() < 1e-9);
        assert_eq!(t.bits_per_raw_sample, Some(10));
        let container = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"vp9","width":640,"height":360}],"format":{"duration":"70.0"}}"#;
        let c = parse_info(container).unwrap();
        assert!(!c.duration_from_stream && (c.duration - 70.0).abs() < 1e-9);
        assert_eq!(parse_hms("01:02:03.5"), Some(3723.5));
        assert_eq!((parse_hms("1:2"), parse_hms("a:b:c"), parse_hms("0:0:0")), (None, None, None));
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

    // ----- validating outputs -----

    fn out_json(w: u32, h: u32, duration: f64, extra: &str) -> String {
        format!(r#"{{"streams":[{{"index":0,"codec_type":"video","codec_name":"h264","width":{w},"height":{h},"duration":"{duration}"{extra}}}],"format":{{"duration":"{duration}"}}}}"#)
    }

    #[test]
    fn encoded_outputs_must_have_the_planned_coded_size_square_pixels_and_no_rotation() {
        let src = with(|i| i.duration = 10.0);
        let enc = Expect::Encoded(1920, 1080);
        assert!(check_output(&out_json(1920, 1080, 10.1, ""), enc, &src, 60.0).is_ok());
        assert!(check_output(&out_json(1920, 1080, 10.1, r#","sample_aspect_ratio":"1:1""#), enc, &src, 60.0).is_ok());
        assert!(check_output(&out_json(1920, 1088, 10.1, ""), enc, &src, 60.0).unwrap_err().contains("size 1920x1088"));
        assert!(check_output(&out_json(1920, 1080, 10.1, r#","sample_aspect_ratio":"4:3""#), enc, &src, 60.0).unwrap_err().contains("not square"));
        assert!(check_output(&out_json(1920, 1080, 10.1, r#","side_data_list":[{"rotation":90}]"#), enc, &src, 60.0).unwrap_err().contains("not square"));
        // Audio, or a second video stream, never ships.
        let audio = out_json(1920, 1080, 10.0, "").replace("]", r#",{"index":1,"codec_type":"audio"}]"#);
        assert!(check_output(&audio, enc, &src, 60.0).unwrap_err().contains("unexpected streams"));
    }

    #[test]
    fn copied_outputs_keep_the_sources_size_rotation_and_pixel_aspect() {
        let sideways = with(|i| (i.width, i.height, i.coded_width, i.coded_height, i.rotation, i.duration) = (1080, 1920, 1920, 1080, 270, 10.0));
        let rotated = r#","side_data_list":[{"rotation":-90}]"#;
        assert!(check_output(&out_json(1920, 1080, 10.0, rotated), Expect::Copy, &sideways, 30.0).is_ok());
        assert!(check_output(&out_json(1920, 1080, 10.0, ""), Expect::Copy, &sideways, 30.0).unwrap_err().contains("displays as"), "rotation was lost");
        assert!(check_output(&out_json(1280, 720, 10.0, rotated), Expect::Copy, &sideways, 30.0).unwrap_err().contains("size 1280x720"));
        let anamorphic = with(|i| (i.width, i.height, i.coded_width, i.coded_height, i.sar, i.duration) = (1920, 1080, 1440, 1080, 4.0 / 3.0, 10.0));
        assert!(check_output(&out_json(1440, 1080, 10.0, r#","sample_aspect_ratio":"4:3""#), Expect::Copy, &anamorphic, 30.0).is_ok());
        assert!(check_output(&out_json(1440, 1080, 10.0, ""), Expect::Copy, &anamorphic, 30.0).unwrap_err().contains("displays as"), "pixel aspect was lost");
    }

    #[test]
    fn duration_is_matched_to_the_stream_but_only_bounded_by_a_container() {
        let enc = Expect::Encoded(1920, 1080);
        // The source's own video duration: within two frames at 30 fps, but at least 0.35 s.
        let stream = with(|i| (i.duration, i.duration_from_stream) = (10.0, true));
        assert!(check_output(&out_json(1920, 1080, 10.3, ""), enc, &stream, 30.0).is_ok());
        assert!(check_output(&out_json(1920, 1080, 9.7, ""), enc, &stream, 30.0).is_ok());
        assert!(check_output(&out_json(1920, 1080, 10.5, ""), enc, &stream, 30.0).unwrap_err().contains("duration"));
        assert!(check_output(&out_json(1920, 1080, 4.0, ""), enc, &stream, 30.0).unwrap_err().contains("duration"), "a truncated encode");
        // A container duration may include a longer audio track: a shorter proxy is expected...
        let container = with(|i| (i.duration, i.duration_from_stream) = (12.0, false));
        assert!(check_output(&out_json(1920, 1080, 10.0, ""), enc, &container, 30.0).is_ok());
        assert!(check_output(&out_json(1920, 1080, 12.2, ""), enc, &container, 30.0).is_ok());
        // ...but not an empty one, nor one that outlives the whole container.
        assert!(check_output(&out_json(1920, 1080, 0.05, ""), enc, &container, 30.0).is_err());
        assert!(check_output(&out_json(1920, 1080, 12.5, ""), enc, &container, 30.0).is_err());
    }

    // ----- keys -----

    #[test]
    fn keys_are_stable_and_sensitive_to_everything_that_shapes_the_proxy() {
        let base = proxy_key("C:\\v\\a.mp4", 100, 5, &single(1920, 1080), Fit::Cover);
        assert_eq!(base, proxy_key("C:\\v\\a.mp4", 100, 5, &single(1920, 1080), Fit::Cover));
        assert_eq!(base.len(), 16);
        assert_eq!(base, "cc8961a5174d8de1", "keys must not drift between builds: update PROXY_VERSION deliberately");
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
        let just_made = make("fresh.mp4", 400, 0.0);
        let (old_failed, new_failed) = (make("old.failed", 1, 9.0), make("new.failed", 1, 1.0));
        let keep = HashSet::from([pinned_old.clone()]);
        // Cap fits two of the three recent files plus the pinned one (the fresh file is exempt but counted).
        prune_with(&dir, &keep, now, 1250, CACHE_MAX_AGE);
        assert!(!old.exists() && !old_failed.exists(), "stale files go regardless of the cap");
        assert!(pinned_old.exists(), "referenced files are never removed");
        assert!(!a.exists(), "least recently used goes first");
        assert!(b.exists() && c.exists() && new_failed.exists());
        assert!(part.exists(), "partial files belong to the worker, not the pruner");
        assert!(just_made.exists(), "a proxy made or used moments ago is never evicted for size");
        prune_with(&dir, &keep, now, 0, CACHE_MAX_AGE);
        assert!(!b.exists() && !c.exists() && pinned_old.exists() && just_made.exists());
        // ...but a stale one goes however it is counted.
        prune_with(&dir, &keep, now + CACHE_MAX_AGE + Duration::from_secs(1), 1 << 40, CACHE_MAX_AGE);
        assert!(!just_made.exists());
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
        assert!(seen.iter().all(|(_, o)| matches!(o, Outcome::Failed(_) | Outcome::Unavailable)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancelled_running_job_does_not_block_its_identical_replacement() {
        let dir = std::env::temp_dir().join(format!("parallax-proxy-redo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("clip.mp4");
        std::fs::write(&src, b"not a video").unwrap();
        let job = Job::new("D1", "local-1", &src, single(1920, 1080), Fit::Cover).unwrap();
        // No worker: build the queue by hand and mark a job as running.
        let shared = Arc::new(Shared { dir: dir.join("cache"), queue: Mutex::default(), wake: Condvar::new() });
        let proxies = Proxies(shared.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        shared.queue.lock().unwrap().running = Some(Running { target: job.target.clone(), key: job.key.clone(), cancel: cancel.clone() });
        assert!(!proxies.enqueue(job.clone()), "an identical job that is running isn't queued twice");
        // Optimization is switched off and back on: the running job is cancelled, and the same
        // job must queue behind it instead of being swallowed by the dying one.
        proxies.cancel_all();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(proxies.enqueue(job.clone()), "the replacement queues");
        assert!(!proxies.enqueue(job), "and is itself deduplicated");
        assert_eq!(shared.queue.lock().unwrap().jobs.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_span_commit_is_all_or_nothing_and_never_overwrites_a_finished_file() {
        let dir = scratch("commit");
        let finals: Vec<PathBuf> = ["k-0.mp4", "k-1.mp4", "k-2.mp4"].iter().map(|n| dir.join(n)).collect();
        let parts: Vec<PathBuf> = finals.iter().map(|f| part_path(f)).collect();
        for p in &parts {
            std::fs::write(p, b"new").unwrap();
        }
        assert!(commit(&parts, &finals).is_ok());
        assert!(finals.iter().all(|f| std::fs::read(f).unwrap() == b"new") && parts.iter().all(|p| !p.exists()));
        // A finished file with this key is complete and may be streaming: it is kept as it is.
        std::fs::write(&finals[1], b"streaming").unwrap();
        for p in &parts {
            std::fs::write(p, b"again").unwrap();
        }
        assert!(commit(&parts, &finals).is_ok());
        assert_eq!(std::fs::read(&finals[1]).unwrap(), b"streaming");
        assert!(parts.iter().all(|p| !p.exists()), "the redundant parts are cleaned up");
        // Member 2's final name is taken by a directory, so its rename fails: what this run
        // already created (member 0) is removed again; nothing partial is left exposed.
        let blocked: Vec<PathBuf> = ["j-0.mp4", "j-1.mp4"].iter().map(|n| dir.join(n)).collect();
        let blocked_parts: Vec<PathBuf> = blocked.iter().map(|f| part_path(f)).collect();
        std::fs::create_dir(&blocked[1]).unwrap();
        std::fs::write(blocked[1].join("keep"), b"x").unwrap();
        for p in &blocked_parts {
            std::fs::write(p, b"new").unwrap();
        }
        assert!(commit(&blocked_parts, &blocked).is_err());
        assert!(!blocked[0].exists(), "the already-renamed output was rolled back");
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
        serde_json::from_str(&ffprobe_json(path, &AtomicBool::new(false)).expect("ffprobe")).unwrap()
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
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=2", "-f", "lavfi", "-i", "sine=duration=3", "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "2M", "-maxrate", "2M", "-bufsize", "2M", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "aac", src.to_str().unwrap()]);
        let job = Job::new("D1", "local-1", &src, single(1280, 720), Fit::Cover).unwrap();
        let info = probe(&src, &AtomicBool::new(false)).unwrap();
        assert_eq!(decide(&info, std::fs::metadata(&src).unwrap().len(), &job.spec, job.fit), ProxyAction::Remux, "this must exercise the stream copy: {info:?}");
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
    fn an_odd_sized_span_is_cut_exactly_and_padded_to_even_outputs() {
        if !ffmpeg_ready() {
            return;
        }
        let dir = scratch("odd-span");
        let src = dir.join("src.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30:duration=1", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", src.to_str().unwrap()]);
        // An odd union at a negative, odd origin: 4:2:0 geometry would refuse or shift this.
        let spec = TargetSpec::span(r(-1921, -61, 3841, 1201), &[r(-1921, -61, 1921, 1201), r(0, 0, 1920, 1080)]);
        for fit in [Fit::Cover, Fit::Contain] {
            let job = Job::new("span:odd", "local-1", &src, spec.clone(), fit).unwrap();
            let outcome = execute(&dir.join("cache"), &job, &AtomicBool::new(false), &|| {});
            let Outcome::Ready(files) = outcome else { panic!("{fit:?}: {outcome:?}") };
            let sizes: Vec<(u64, u64)> = files.iter().map(|f| {
                let j = probe_streams(f);
                (j["streams"][0]["width"].as_u64().unwrap(), j["streams"][0]["height"].as_u64().unwrap())
            }).collect();
            assert_eq!(sizes, [(1922, 1202), (1920, 1080)], "{fit:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_remux_that_fails_falls_through_to_a_transcode_instead_of_failing_the_job() {
        if !ffmpeg_ready() {
            return;
        }
        let dir = scratch("remux-fallback");
        let src = dir.join("src.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=2", "-f", "lavfi", "-i", "sine=duration=2", "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "2M", "-maxrate", "2M", "-bufsize", "2M", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "aac", src.to_str().unwrap()]);
        let job = Job::new("D1", "local-1", &src, single(1280, 720), Fit::Cover).unwrap();
        let info = probe(&src, &AtomicBool::new(false)).unwrap();
        assert_eq!(decide(&info, std::fs::metadata(&src).unwrap().len(), &job.spec, job.fit), ProxyAction::Remux, "{info:?}");
        let cache = dir.join("cache");
        let copies = std::sync::atomic::AtomicU32::new(0);
        let runner = |args: &[OsString], cancel: &AtomicBool| {
            if args.iter().any(|a| a == "copy") {
                copies.fetch_add(1, Ordering::Relaxed);
                return Run::Failed("the copy didn't take".into());
            }
            run_ffmpeg(args, cancel)
        };
        let outcome = execute_with(&cache, &job, &AtomicBool::new(false), &|| {}, &runner);
        let Outcome::Ready(files) = outcome else { panic!("{outcome:?}") };
        assert_eq!(copies.load(Ordering::Relaxed), 1, "the copy was tried first");
        assert!(!job.failed(&cache), "a failed copy is not a failed job");
        let json = probe_streams(&files[0]);
        assert_eq!((json["streams"].as_array().unwrap().len(), json["streams"][0]["width"].as_u64()), (1, Some(1280)));
        assert!(!cache.read_dir().unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".part.mp4")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_already_finished_proxy_is_returned_untouched_without_probing_or_encoding() {
        let dir = scratch("dedup");
        let src = dir.join("src.mp4");
        std::fs::write(&src, b"not a video").unwrap();
        let job = Job::new("D2", "local-1", &src, single(1920, 1080), Fit::Cover).unwrap();
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&job.outputs(&cache)[0], b"streaming right now").unwrap();
        let started = AtomicBool::new(false);
        let outcome = execute(&cache, &job, &AtomicBool::new(false), &|| started.store(true, Ordering::Relaxed));
        assert_eq!(outcome, Outcome::Ready(job.outputs(&cache)));
        assert!(!started.load(Ordering::Relaxed));
        assert_eq!(std::fs::read(&job.outputs(&cache)[0]).unwrap(), b"streaming right now");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_hung_or_cancelled_probe_is_killed_instead_of_wedging_the_worker() {
        if !ffmpeg_ready() {
            return;
        }
        // `-re` makes this behave like a wedged tool: a 60 s job that would run in real time.
        let hang = || {
            let mut cmd = quiet("ffmpeg");
            cmd.args(["-hide_banner", "-v", "error", "-nostdin", "-re", "-f", "lavfi", "-i", "testsrc=duration=60:size=320x240:rate=30", "-f", "null", "-"]);
            cmd
        };
        let began = Instant::now();
        assert!(run_bounded(hang(), &AtomicBool::new(false), Duration::from_millis(300)).is_none());
        assert!(began.elapsed() < Duration::from_secs(10), "timed out promptly: {:?}", began.elapsed());
        // Cancelling stops it just as fast.
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let began = Instant::now();
        assert!(run_bounded(hang(), &cancel, Duration::from_secs(120)).is_none());
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        canceller.join().unwrap();
        // A normal, fast probe still answers, and a missing file reads as no answer.
        let dir = scratch("probe-bounded");
        let src = dir.join("src.mp4");
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:duration=1", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", src.to_str().unwrap()]);
        assert!(ffprobe_json_bounded(&src, &AtomicBool::new(false), Duration::from_secs(30)).is_some_and(|j| j.contains("\"width\": 320")));
        assert!(ffprobe_json_bounded(&dir.join("missing.mp4"), &AtomicBool::new(false), Duration::from_secs(30)).is_none());
        assert!(probe(&src, &AtomicBool::new(true)).is_none(), "an already-cancelled probe gives up");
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

    #[test]
    fn check_output_validates_rotation_and_sar_directly() {
        let src = with(|i| {
            (i.width, i.height, i.coded_width, i.coded_height, i.rotation, i.sar) = (1080, 1080, 1080, 1080, 180, 1.0);
        });
        let rot180 = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1080,"height":1080,"sample_aspect_ratio":"1:1","r_frame_rate":"60/1","duration":"11.75","side_data_list":[{"rotation":180}]}]}"#;
        // Transcode must reject 180° rotation even though display dimensions stay 1080x1080.
        assert!(check_output(rot180, Expect::Encoded(1080, 1080), &src, 60.0).is_err());
        // Copy must accept matching 180° rotation and reject stripped rotation.
        assert!(check_output(rot180, Expect::Copy, &src, 60.0).is_ok());
        let rot0 = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1080,"height":1080,"sample_aspect_ratio":"1:1","r_frame_rate":"60/1","duration":"11.75"}]}"#;
        assert!(check_output(rot0, Expect::Copy, &src, 60.0).is_err());
        // Transcode must reject a subtle non-square SAR that rounding would otherwise hide.
        let bad_sar = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":100,"height":100,"sample_aspect_ratio":"102:100","r_frame_rate":"60/1","duration":"11.75"}]}"#;
        assert!(check_output(bad_sar, Expect::Encoded(100, 100), &info(), 60.0).is_err());
    }
}
