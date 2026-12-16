# Changelog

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
