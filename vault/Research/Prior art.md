---
tags: [parallax, research]
---
# Prior art & sources

- **Lively Wallpaper** (C#, GPL-3) — reference for Windows WorkerW technique: send `0x052C` to `Progman`, then parent window to the `WorkerW` behind `SHELLDLL_DefView`. Win11 24H2+ moved `WorkerW` to be a *child* of `Progman`; must handle both layouts.
- **Weylus / wallpaper.rs crate** — single cross-platform static setter (no per-monitor). Not enough for us on Windows.
- **IDesktopWallpaper** COM (Win8+) — per-monitor static wallpaper, `GetMonitorDevicePathAt` + `GetMonitorRECT` for matching.
- **swww / hyprpaper / xwinwrap** (Linux), **Plash** (macOS, desktop-level window) — future backends.

## Free wallpaper APIs (checked 2026-12-17)
- **Wallhaven** `https://wallhaven.cc/api/v1/search` — no key for SFW; `ratios=9x16`, `atleast=WxH`, `sorting=toplist`. Verified returns portrait 1080x1920 results. ✅ primary
- **NASA Images** `images-api.nasa.gov` — no key, mostly landscape. Deferred.
- Pexels / Unsplash — need API key. Deferred.
