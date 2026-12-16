---
tags: [adr]
status: accepted
date: 2026-12-17
---
# ADR-001: Tauri 2 + vanilla TypeScript
- **Decision:** Rust core on Tauri 2; UI in vanilla TS + Vite (no framework).
- **Why:** Rust speed, small binary, cross-platform windowing + monitor API (`available_monitors`). WebView renders video/shaders natively, so live wallpapers reuse the same engine. Vanilla TS keeps the dep tree small (Karpathy: simplicity first).
- **Cost:** WebView2 on Windows (preinstalled on Win11), WebKitGTK on Linux.
