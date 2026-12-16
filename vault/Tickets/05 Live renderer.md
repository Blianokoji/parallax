---
tags: [ticket]
---
# 05 Live renderer

**Done when:** live.html + src/live: WebGL2 scenes adapting to aspect; video host with fit modes; pause when hidden; mountScene API reused by UI preview.

## Notes

## Neon notes
- **Scenes (`src/live/scenes.ts`)**: Implemented 5 calm, aspect-adaptive WebGL2 fragment-shader scenes keeping the exact `SceneMeta` / `SCENES` / `SceneHandle` / `mountScene(canvas, id)` contract:
  - `aurora` — 3 layered northern-light ribbons with vertical curtain striations, sparse sky stars, and calm bottom mist sheen.
  - `tides` — 6 layered sumi-ink wave silhouettes with slow opposing parallax, moonlit atmospheric glow, and subtle crest rims.
  - `nebula` — two-stage domain-warped fbm dust clouds (axis rotates smoothly between landscape and portrait) plus 3-layer sparse twinkling stars.
  - `dunes` — twilight gradient sky, circular drifting dusk sun glow (centered in portrait, rule-of-thirds in landscape), and 5 layered desert ridges shaded by a smooth light sweep.
  - `grid` — receding perspective floor with `fwidth`-filtered anti-aliased grid lines + Nyquist horizon fade, dark sky stars, and soft cyan-violet horizon bloom.
- **Aspect & framing**: Every scene uses isotropic coordinates `(gl_FragCoord.xy - 0.5 * u_res) / min(u_res.x, u_res.y)` (zero stretching across 9:16, 10:16, 3:4, 16:9, 21:9, 32:9) paired with `uv.y` vertical anchors and a smooth `portrait` blend factor so focal elements re-center and fill portrait screens naturally.
- **Performance & lifecycle choices**:
  - Vertex-less fullscreen triangle via `gl_VertexID` + empty VAO (no vertex buffers), shared `compileProgram` helper, 4-octave fbm, single-pass rendering with screen-space dithering to suppress 8-bit dark-sky banding.
  - WebGL2 context requests `powerPreference: "low-power"`, `alpha: false`, `antialias: false`, `depth: false`, `stencil: false`.
  - Backing buffer DPR capped at `1.5`, tracked via `ResizeObserver`, animation loop capped to ~60fps (`1000 / 62` ms threshold to avoid 60Hz jitter drops while throttling 120Hz+ displays).
  - Pauses RAF when `document.hidden` (accumulated `elapsed` time prevents jump on resume), renders a single still frame when `prefers-reduced-motion: reduce` is active (re-drawing on resize), handles `webglcontextlost`/`restored`, falls back to per-scene CSS gradients when WebGL2 is unavailable, and frees VAO/program/listeners on `dispose()` without calling `loseContext()` so callers can reuse `<canvas>` elements cleanly.
- **Live host (`live.html`, `src/live/live.ts`)**: Black background, `cursor: none`, `overflow: hidden`, `user-select: none`. Supports `kind=scene&id=<id>` and `kind=video&src=<url>&fit=cover|contain|fill` (muted/loop/autoplay/playsinline, paused when `document.hidden`, default `cover`), and logs `console.error` on black screen for missing/unknown params without throwing.
- **Verified**: `npm run typecheck`, `npm run build`, browser visual checks of all 5 scenes in 16:9 landscape (`1280×720`) and 9:16 portrait (`540×960`) plus `aurora` in 32:9 ultrawide (`1920×540`) — visual review caught and fixed a vertical `sign()` lighting seam in `dunes`. Also verified 240×135 thumbnail mount/dispose idempotency, unknown-param black-screen error logging, and `<video>` attributes/fit CSS.
- **Unverified**: Real local MP4/WebM playback through Tauri's `asset://` protocol inside Windows `WorkerW` WebView2, live GPU frame-time profiling on integrated laptops, `prefers-reduced-motion` OS toggle, `document.hidden` pause under minimized/occluded Tauri windows, and WebGL2-absent fallback path in an environment without WebGL2.
