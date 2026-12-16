---
tags: [parallax, team]
---
# Team

| Agent | Model | Owns |
|---|---|---|
| Lead (Opus) | claude-opus-5-5 | Architecture, Rust core (`monitors`, `library`, `suggest`, `apply`, config), main UI |
| Sol | codex gpt-6.2-sol | `src-tauri/src/desktop/` — OS desktop integration (WorkerW pinning, per-monitor static wallpaper) |
| Neon | antigravity gemini-4-neon | `src/live/` + `live.html` — live scene renderer (WebGL2 shaders, video host) |

One owner per file set. Contracts live in [[Spec#Seams]].
