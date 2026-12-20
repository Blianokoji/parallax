---
tags: [ticket, performance, bug]
issue: 14
owner: Sonnet
reviewer: [Opus, Sol, Neon]
---
# 16 Large live video lag and memory fix (GH #14)

**Done when:** Large (~50–100+ MB) 4K60 live wallpapers run smoothly across single and multi-monitor desks without stutter or runaway RAM/CPU:
1. `media.rs` sends `Cache-Control: no-store` on video routes (keeping `max-age=3600` on images/posters), streams in `512 KiB` chunks, and supports separate `px-<key>` proxy routes; `live.ts` drops wasteful `willChange`/`translateZ(0)`, checks real playback progress before stall reloads, and guards `clockSync` around startup/loop wrap.
2. Per-monitor Windows occlusion & session-lock watcher (`desktop/occlusion.rs`) pauses covered monitors after 2 consecutive covered samples (~500 ms) and resumes immediately on uncover (≤250 ms) via host `eval` (zero Tauri IPC on live windows), pausing both videos and WebGL2 scenes.
3. Display-matched silent faststart closed-GOP (`-bf 0 -an`) H.264 proxy pipeline (`proxy.rs`) optimizes oversized/high-bitrate/audio-bearing videos asynchronously (and pre-slices spanned videos per member in one FFmpeg decode pass with `&sliced=1`), protected by a Windows Job object, `ffprobe` validation, 1.5 GiB LRU cap, seamless hot-swap, and an "Optimize videos for display" setting (default on).

See [[Live video performance]] (Opus + Sol + Neon unified plan).
