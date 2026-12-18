---
tags: [ticket, bug, performance]
issue: 2
owner: Sonnet
reviewer: Sol
---
# 10 Video lag and memory fix (GH #2)

**Done when:** Local videos stream smoothly via an OS-agnostic loopback Range HTTP server (`127.0.0.1:0` + per-session token + allowlist) with zero main-thread asset-protocol bounces; `import_files` probes video dimensions and caches lightweight JPEG poster thumbnails; UI never autoplays full-res videos in grid/map and explicitly disposes `<video>` elements in `disposeRegion()`; closing `main` destroys the main window (recreated from tray); `live.ts` hardens video layer promotion & recovery.

## Root causes (Opus + Neon)
- Backend: Tauri `asset://` protocol chunks at 1000 KiB and dispatches every chunk through the main thread via `wry` (`SHCreateMemStream`). `import_files` sets `thumb = src` with `(0,0)` dims. Close-to-tray hides `main` without freeing WebView2 memory.
- Frontend: `src/main.ts` creates autoplaying full-res `<video>` in every grid card, monitor map tile, and inspector preview; `disposeRegion()` never releases `<video>` elements on re-renders/`ResizeObserver`; no `visibilitychange` video pause.
