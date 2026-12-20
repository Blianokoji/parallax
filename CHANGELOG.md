# Changelog

## v0.4.1 — 2026-12-20
- **CI test fix:** Updated `proxy.rs` unit-test fixtures and golden key hash for `PROXY_VERSION = 2` and direct rotation/SAR validation so Windows, macOS, and Ubuntu release workflows pass cleanly.

## v0.4.0 — 2026-12-20
Smooth multi-screen playback and lower RAM/CPU for large (50–100 MB+) live wallpapers (closes #14 via 3-way reviewed PR #15):
- **Per-monitor occlusion & session-lock auto-pause (`desktop/occlusion.rs`, `live.rs`, `live.ts`, `scenes.ts`):** Pure-Rust rect-union coverage checks against `DWMWA_EXTENDED_FRAME_BOUNDS` (filtering out cloaked, minimized, transparent, toolwindow, non-opaque layered, and shell windows) plus independent `WTSQuerySessionInformationW` lock detection; pauses covered displays after 2 consecutive covered samples (~500 ms) and resumes immediately on uncover (≤250 ms) via host-side `eval` with zero Tauri IPC capabilities on live windows, pausing both videos and WebGL2 scenes while preserving painted frames.
- **Display-matched & pre-sliced span video proxies (`proxy.rs`, `lib.rs`, `config.rs`):** Automatically optimizes oversized/high-bitrate/audio-bearing live videos asynchronously into silent, closed-GOP (`-bf 0 -an`), `faststart` H.264 proxies matched to display resolution (preserving up to 60 fps, skipping 10-bit/HDR safely, losslessly remuxing when only audio/faststart needs fixing, and pre-slicing spanned videos into per-member streams in one FFmpeg decode pass with `&sliced=1`). Runs at below-normal priority inside a Windows Job object (`KILL_ON_JOB_CLOSE`), validates rotation/SAR/dimensions/duration via bounded `ffprobe`, caps cache at 1.5 GiB LRU with route pinning during seamless hot-swaps, and adds an **"Optimize videos"** toggle (default on) + Inspector optimization status.
- **Loopback server & playback hygiene (`media.rs`, `live.ts`):** Sends `Cache-Control: no-store` on video routes (stopping WebView2 from copying 100 MB MP4s into disk cache) while keeping `max-age=3600` on images/posters, increases transfer chunks to `512 KiB`, drops wasteful `willChange`/`translateZ(0)` compositor hints, verifies actual playback progress before stall reloads, and resets `playbackRate` cleanly around loop boundaries.

## v0.3.1 — 2026-12-20
- **Spanning UI discoverability:** Upgraded the monitor-map span bracket from a faint grey hairline into a crisp drafting-sheet interactive pill (`Span N displays · 32:9`) sitting above selected screens, added an **Ultrawide span** quick-action card right inside the display Inspector whenever a selected display can span with neighbors, and linked `Part of ...` back to the span Inspector.

## v0.3.0 — 2026-12-20
Ultrawide & multi-screen wallpaper spanning plus source-available IP-protecting licensing (closes #11 and #12 via PR #13):
- **Automatic span group detection (#11):** Detects compatible adjacent rows or columns of displays (same orientation, `0–16 px` seam gap, `>= 85%` shared edge, `>= 85%` resolution match & common cross-axis band, excluding non-member occlusions), exposing contiguous runs (`2+` displays including sub-runs) with stable canonical `span:` IDs and familiar ratio labels (`21:9`, `32:9`, `48:9`).
- **Ultrawide discovery & ranking (#11):** Ranks native-or-larger candidates first (`5120×1440` / `3840×1080` ahead of `3200×900` while keeping near-ratio matches discoverable), replaces the rigid `0.12` global log-ratio cutoff with graceful widening, adds tiered Wallhaven `ratios` + `atleast` floors, fixes Wikimedia's `>1080` filter (`filew:>2559 fileh:>1079` so exact `1080p` panoramas appear), fetches larger CMA batches with `Unknown fit`, and caps Pixabay video floors for crisp `cover`-cropped 4K spans.
- **Static & live multi-monitor spanning (#11):** Single-decode Rust image slicer (`span.rs`) generates pixel-exact per-monitor tiles for Fill, Fit (`#0e1013` matte), and Stretch without allocating a union-sized bitmap, staged atomically and applied per monitor via `IDesktopWallpaper::SetWallpaper` (keeping `DWPOS_FILL` globally so unrelated displays like portrait screens stay untouched). Live videos and WebGL2 scenes run as one synchronized per-monitor session (shared wall-clock epoch + `u_span_offset`/`u_span_res` for 0 ms shader drift; shared loopback route + DPR-normalized viewport offset + drift sync for video).
- **Ownership, persistence, split & drafting-sheet UI (#11):** Persisted `spanAssignments` with single-ownership displacement, full rollback on save/apply failure, startup/hot-plug reconciliation (auto-rebuilds on shift, suspends & tears down live/fallbacks on disconnect/rotation while keeping the span for reconnection), single Recent history entry per span apply, keyboard-focusable **Span displays** brackets, redlined bounding elevation, continuous clipped preview, **Apply to N displays**, and **Split span**.
- **License & contributor grant (#12):** Replaced `MIT` with verbatim **PolyForm Noncommercial 1.0.0** (`PolyForm-Noncommercial-1.0.0`) in `LICENSE`, `Cargo.toml`, and `README.md`, and added `CONTRIBUTING.md` with a plain-English inbound Contributor License Agreement granting `Blianokoji` full distribution and commercial relicensing rights.

## v0.2.0 — 2026-12-18
Stability, video performance, persistence, history, and new wallpaper sources (closes #1–#5 via peer-reviewed PRs #6–#10):
- **Multi-screen live stability (#1, PR #6):** Single-instance guard, cached & validated `WorkerW` HWND (no repeated `0x052C` storms), serialized atomic live-window swaps with async oneshot placement, crash panic hook with rotating `$APPLOG/parallax.log`, and WebView2 `ProcessFailed` auto-recovery with 60s stable reset.
- **Smooth video playback & low memory (#2, PR #7):** OS-agnostic `127.0.0.1` HTTP `206` Range streaming server with per-session random token (keeps video streaming completely off the UI thread), automatic `ffprobe`/`ffmpeg` video dimension probing & lightweight cached JPEG posters, zero-autoplay library grid & monitor map, explicit `<video>` decoder release on re-renders/hidden state, and main window destroy-on-close-to-tray (recreated on demand).
- **Reboot & poweroff persistence (#3, PR #8):** OS-agnostic "Start on login" (`tauri-plugin-autostart`, hidden `--autostart` tray launch, synced top-bar & tray toggles), resilient 30s startup reconcile loop restoring live and static wallpapers, EDID-backed stable Windows monitor IDs with legacy key migration, and `sync_all()` atomic config saves.
- **Current wallpaper & Recent history (#4, PR #9):** Inspector always shows a dedicated **Current wallpaper** readout for the selected display (with "Back to current" when previewing), and a new **Recent** library tab logs up to 50 recent wallpapers with display/time metadata, preview, re-apply, and keyboard-accessible removal.
- **Additional wallpaper sources (#5, PR #10):** Added zero-config **Wikimedia Commons** and **Cleveland Museum of Art** CC0 fine art, plus optional-key **Pixabay Videos** (cached locally & streamed off the main thread).

## v0.1.1 — 2026-12-17
Security and reliability fixes from the code review:
- Cache filenames are validated (no path traversal), and every download redirect is re-checked against the Wallhaven allowlist.
- The file picker runs in Rust, so only files you pick reach the asset scope. Live wallpaper windows get no IPC permissions.
- Apply refuses local files that aren't in your library.
- Live windows get unique labels, which fixes a race when switching live wallpapers. A failed switch leaves the previous one running.
- Display ids no longer depend on screen position, so assignments survive rearranging displays.
- Local item ids stay unique after removals. Assigned local files stay readable after a restart.
- COM init/uninit is balanced. UNC paths work for static wallpapers.
- An unreadable config is backed up instead of being silently overwritten.
- UI: guards against async races when switching displays or tabs mid-request.

## v0.1.0 — 2026-12-17
- Multi-monitor map that is accurate to scale, with orientation and ratio detection (portrait and landscape)
- Library: Wallhaven search filtered by ratio, local images and videos, five adaptive WebGL live scenes
- Fit score and crop hatching for each display
- Static per-monitor wallpapers (Windows) and live wallpapers behind the desktop icons (Windows, including 24H2+)
- Fill / Fit / Stretch, preview in the map and the inspector, tray mode, assignments restored on launch
