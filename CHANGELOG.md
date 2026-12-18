# Changelog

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
