---
tags: [adr]
status: accepted
date: 2026-12-17
---
# ADR-003: Library = Wallhaven + local files + built-in scenes
- Wallhaven search proxied through Rust (no CORS, no key), filtered by the selected monitor's ratio.
- Local images/videos imported with a file dialog; dimensions probed for ratio scoring.
- Built-in generative scenes (WebGL2) adapt to any aspect ratio — guaranteed portrait-capable live wallpapers with no downloads.
