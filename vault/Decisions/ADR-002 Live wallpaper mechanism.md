---
tags: [adr]
status: accepted
date: 2026-12-17
---
# ADR-002: Live wallpaper = borderless webview pinned behind desktop icons
- One Tauri `WebviewWindow` per monitor with a live assignment, loading `live.html?kind=video|scene&...`.
- Windows: reparent HWND into the desktop `WorkerW` (both pre-24H2 and 24H2+ layouts).
- Static images use `IDesktopWallpaper::SetWallpaper(monitor)` so they persist after the app exits.
- Non-Windows (v0.1): static via best-effort backend, live windows shown as desktop-level windows where supported; documented as limited.
