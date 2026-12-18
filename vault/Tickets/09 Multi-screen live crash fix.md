---
tags: [ticket, bug]
issue: 1
owner: Sol
reviewer: Sonnet
---
# 09 Multi-screen live crash fix (GH #1)

**Done when:** Applying live wallpapers across 2+ screens never crashes or leaves orphan windows; single-instance guard active; cached `WorkerW` HWND avoids repeated `0x052C`; atomic per-monitor live-window swap + async oneshot; panic hook logs to `$APPLOG/parallax.log`; `WindowEvent::Destroyed` & Windows `ProcessFailed` recovery wired.

## Root causes (Opus + Neon)
- `desktop/windows.rs`: `desktop_layer()` re-sends `0x052C` twice on every `pin_behind_icons`, risking Explorer `WorkerW` recreation while an existing live child window is attached, plus blocking main thread up to 2s per monitor.
- `live.rs`: `close()` and `insert()` lock separately without per-monitor serialization -> orphan live windows; `recv_timeout(5s)` blocks tokio worker.
- `lib.rs` / `Cargo.toml`: missing `tauri-plugin-single-instance`; `panic = "abort"` kills process silently with no crash log; no `WindowEvent::Destroyed` cleanup; no WebView2 `ProcessFailed` or Explorer/display-change recovery.
