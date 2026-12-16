---
tags: [ticket]
---
# 04 Desktop backend Windows

**Done when:** desktop::set_static_wallpaper via IDesktopWallpaper; desktop::pin_behind_icons via WorkerW (pre-24H2 and 24H2+). Non-Windows fallbacks compile.

## Notes
- 2026-12-17: Sol (Codex) failed at start: ChatGPT usage limit (resets 2:15 AM). Lead implemented instead.
- Implemented `IDesktopWallpaper` per-monitor static (exact rect match, else largest overlap — `desktop::best_match`, unit tested) and WorkerW pinning: 24H2+ child-of-Progman first, then legacy top-level WorkerW, then Progman + HWND_BOTTOM.
- Uses `windows` 0.62 (same version tauri pulls in, one copy).
- Unverified until manual run on this PC (build 26300).
