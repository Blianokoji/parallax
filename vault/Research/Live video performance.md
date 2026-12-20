---
tags: [research, performance, video, architecture]
authors: [Opus, Sol, Neon]
date: 2026-12-20
---
# Live Video Lag & Large-Memory Fix (Opus + Sol + Neon Plan)

## Measured Baseline (2026-12-20)
- **Hardware:** Hybrid Intel UHD Graphics + NVIDIA GeForce RTX 4050 Laptop GPU (external `DISPLAY5` & `DISPLAY6` wired to RTX 4050, both `1920×1080 @ 1.00×`).
- **Active workload:** Two `3840×2160 @ 60 fps` H.264 High L5.2 videos (`14–22 Mbps`, 27–55 MB; user also runs ~100 MB clips) — `local-1` and `local-4` carry AAC audio tracks longer than their video streams (`11.754s` vs `11.750s`, `33.333s` vs `33.317s`).
- **Measured footprint (2 live videos + main UI):**
  - `msedgewebview2.exe` (`gpu-process`): **294 MB, 28.1% CPU core**
  - `msedgewebview2.exe` (`renderer` × 3): **344 MB, 11.6% CPU core**
  - `msedgewebview2.exe` (`browser` + `NetworkService`/`AudioService`/`StorageService`/`crashpad`): **217 MB**
  - `parallax.exe`: **76 MB, 0.0% CPU**
  - **Total: ~930 MB RAM & ~40% CPU core continuously**, even when maximized windows completely cover both displays.

## Architecture Decision (Unanimous: Opus + Sol + Neon)
Stay on WebView2 for this release (defer native `IMFMediaEngine` until post-optimization telemetry justifies a second backend) and eliminate all five measured load drivers through three cleanly layered modules:

### 1. Loopback Server & Playback Hygiene (`media.rs`, `live.ts`)
- **`media.rs`:** Send `Cache-Control: no-store` on all video routes (`mp4`, `m4v`, `webm`, `mov`) while keeping `Cache-Control: private, max-age=3600` on images/posters. Increase streaming `CHUNK` from `128 KiB` to `512 KiB`. Add a separate `proxies` route map (`px-<key>`) so hot-swapping from original to proxy never mutates an in-flight Range response.
- **`live.ts`:**
  - Drop `willChange = "transform"` and `transform = "translateZ(0)"` on `<video>` (avoids extra full-frame compositor layer copy / MPO blocking).
  - Fix the `stalled` handler: instead of calling `video.load()` blindly after 3 s (which resets shallow-buffer playback on large clips), sample `video.currentTime` and only reload if playback actually failed to advance while expected to be playing.
  - Suppress span `clockSync` rate nudges during startup, seeks, and within `0.5 s` of the loop wrap boundary; resume clean sync after playback progresses.
  - Combine host occlusion pause and `document.hidden` into a single `isActive()` predicate (`hostActive && !document.hidden`), exposed via idempotent `window.__parallaxSetActive(active, rev)` (strictly monotonic revision check). Live windows retain **zero Tauri IPC permissions**.

### 2. Per-Monitor Windows Occlusion & Lock Auto-Pause (`desktop/occlusion.rs`, `live.rs`, `live.ts`, `scenes.ts`)
- **Pure-Rust coverage engine (cross-platform & unit-tested):**
  - Given a monitor's work area (`rcWork`, inset by `2 px` tolerance) and an ordered list of occluding rectangles, compute whether their union completely covers the target rectangle using exact coordinate-compressed grid / rectangle subtraction (zero GDI `HRGN` handle leaks, handles single maximized windows, two side-by-side snapped halves, and multi-monitor spanning windows).
  - Strict window filter (false negative = keeps playing is acceptable; false positive = pauses visible wallpaper is a bug):
    - Include only visible, non-minimized (`!IsIconic`), non-cloaked (`DWMWA_CLOAKED == 0`) top-level windows above desktop.
    - Exclude `Progman`, `WorkerW`, `Shell_TrayWnd`, `Shell_SecondaryTrayWnd`, `XamlExplorerHostIslandWindow`, `WS_EX_TRANSPARENT`, `WS_EX_TOOLWINDOW`, and `WS_EX_LAYERED` unless `GetLayeredWindowAttributes` confirms `LWA_ALPHA` with `alpha == 255` and no color key.
    - Measure window bounds via `DWMWA_EXTENDED_FRAME_BOUNDS` (physical pixels).
    - Also accept fullscreen coverage of `rcMonitor` (games / borderless fullscreen) or `rcWork` (maximized apps with visible taskbar).
- **Windows watcher thread (`desktop/occlusion.rs`):**
  - Runs only while at least one live window exists; `250 ms` evaluation interval off the UI thread.
  - Polls workstation lock via `WTSQuerySessionInformationW(WTSSessionInfoEx)` (`WTS_SESSIONSTATE_LOCK`, best-effort → assume unlocked on error).
  - **Hysteresis:** Pause a monitor after **2 consecutive covered/locked evaluations (~500 ms)** to absorb Alt+Tab and peeks; **resume immediately** on the first uncovered/unlocked evaluation (`<= 250 ms`).
  - Dispatches only state transitions (`window.eval("window.__parallaxSetActive?.(bool, rev)")`) on the UI thread, keyed by `(label, active)` so newly staged or recovered windows always receive current state.
  - On pause: video calls `pause()` (retaining its painted frame so reveal has zero black flash) and cancels pending retry/sync timers; WebGL2 scenes cancel rAF. On resume: independent videos resume where paused; span members seek once to the shared epoch before resuming `clockSync`; scenes redraw immediately and restart rAF.

### 3. Display-Matched & Pre-Sliced Span Video Proxies (`proxy.rs`, `library.rs`, `live.rs`, `config.rs`, `lib.rs`, `main.ts`)
- **Trigger (when `optimize_live_videos` is enabled, default `true`, and `ffmpeg` + `ffprobe` are available):**
  - Inspect source via quiet `ffprobe` (video stream index, display width/height with rotation, codec, `pix_fmt`, color transfer/primaries, fps, duration, bitrate, audio stream presence) + lightweight Rust MP4 top-level atom order check (`moov` before `mdat`).
  - **Skip 10-bit / HDR sources** (`pix_fmt` containing `10`/`12`/`16` or `p010`, or `smpte2084`/`arib-std-b67` transfer) to avoid color washout.
  - **Remux fast-path (`-c:v copy -an -sn -dn -movflags +faststart`):** if H.264/VP9 single-monitor source needs no downscale (`scale >= 0.85`), bitrate is within budget, fps <= 60, and has no B-frame edit list issue, but has audio or tail `moov`.
  - **Transcode trigger:** any of:
    1. Span video with `2+` members (pre-slice into per-member monitor-sized proxies in ONE FFmpeg decode pass!)
    2. Needed pixel count <= 60% of source (e.g., 4K on 1080p)
    3. Bitrate > 1.5× target bitrate (`8 Mbps` at 1080p60, scaled linearly by pixel count & fps, clamped `3–24 Mbps`)
    4. Codec is not H.264 or VP9, or fps > 60
    5. Audio track present or tail `moov` when remux isn't eligible
- **Target sizing:**
  - Single monitor: reuse `span.rs` `placement` math (`Cover`/`Fill` → max scale, `Contain` → min scale, clamped `<= 1.0`), quantized **up** to height buckets `{720, 1080, 1440, 2160}` along source aspect, rounded to even dimensions. Preserves up to 60 fps (`fps=60` only if `src_fps > 60`).
  - **Spanned video:** One FFmpeg decode pass using `scale` + `pad`/`crop` matching `span.rs` `placement` into union space, `split=N`, and `crop=w:h:x:y` per member → N member-sized files of identical duration. Live span windows load their member slice with `&sliced=1` so `live.ts` skips union-sized CSS scaling (`object-fit: fill`) while keeping `clockSync`!
- **Encode profile & process hygiene:**
  - `-hide_banner -v error -y -nostdin -i SRC -map 0:v:0 -an -sn -dn -map_metadata -1 ... -c:v <enc> -profile:v high -bf 0 -g <2*fps> -pix_fmt yuv420p -movflags +faststart OUT.part.mp4`
  - Session-probed encoder fallback chain: `h264_nvenc` → `h264_qsv` → `h264_mf` → `libx264 -preset veryfast -crf 22 -threads 2`.
  - Windows `CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS` (0x08004000) attached to a Win32 **Job object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)** so no orphan `ffmpeg` ever survives Parallax exit.
  - Global serialized worker queue (1 job at a time, newest apply prioritized); cancels superseded/removed jobs and deletes `.part.mp4`. Startup sweeps leftover `*.part.mp4`.
- **Keying, validation, caching & hot-swap:**
  - `key = hash(PROXY_VERSION, canonical_path, file_len, mtime, target_spec, fit)`.
  - Stored in `$APPCACHE/proxies/{key:016x}.mp4` (or `{key:016x}-{member_idx}.mp4` for spans).
  - Validate with `ffprobe` (video stream present, expected `w×h`, 0 audio streams, duration within `max(0.35s, 2 frames)` of source video duration) before atomic rename. Write `{key}.failed` on total encoder failure so restart doesn't loop forever.
  - **1.5 GiB LRU cache cap** (touch mtime on use; never delete actively referenced or staged proxies; prune unreferenced proxies older than 7 days or above budget).
  - **Apply/restore flow:** If proxy is ready, open immediately with `px-<key>`. Otherwise open original immediately, enqueue optimization, and when ready: re-verify assignment/span still matches under `operations` lock, register `px-<key>` in `Media`, stage replacement window(s) behind the existing window(s), release lock for a brief `800 ms` first-frame settle, re-verify generation under lock, and publish (destroying old window smoothly with no blank screen).
- **UI (`DESIGN.md`):**
  - Persisted `optimizeLiveVideos: bool` (default `true`) in `config.json` + toggle in the UI ("Optimize videos for display").
  - Main-window `proxy-status` event showing subtle `"Optimizing for display…"` status while encoding (and graceful `"unavailable"` when `ffmpeg` is missing).

## Acceptance Criteria
- Original video files are never modified (byte-identical).
- Covered monitors pause live videos & WebGL2 scenes within ~750 ms and resume within ≤250 ms with no black flash; uncovered monitor on dual-screen keeps playing; lock screen pauses all live wallpapers.
- 4K60 single & spanned videos optimize automatically to silent faststart closed-GOP H.264 proxies (single-pass pre-sliced for spans), eliminating audio-tail loop freezes and cutting WebView2 GPU/RAM/CPU footprint sharply.
- Live windows retain zero Tauri IPC capabilities.
- All pure-Rust logic (coverage subtraction, window filtering, trigger table, target sizing/bucketing, span filter graph, proxy keys, `media.rs` `no-store` vs `max-age`) + `ffmpeg`-gated integration tests pass alongside strict Clippy, TypeScript typecheck, and Vite build.
