---
tags: [research, architecture, spanning]
authors: [Sol, Hydrogen]
date: 2026-12-20
---
# Ultrawide & Multi-Screen Spanning

Synthesized from **Sol's architecture spec** and **Hydrogen's technical research**.

## 1. Span Group Detection (`src-tauri/src/monitors.rs`)

Use physical virtual-desktop `Rect` (`i32` origin, `u32` size, half-open intervals, edges computed in `i64`) and stable monitor IDs from `monitors::list`. Display DPI scale does not affect compatibility.

- **Orientation:** Every member must have the same existing `Orientation` (`Landscape` or `Portrait`). Exclude square, zero-sized, overlapping, and mirrored displays.
- **Adjacency:**
  - Horizontal pair (left → right): `0 <= right.x - left.right <= 16 px` and vertical shared-edge overlap `>= 85%` of the shorter height.
  - Vertical pair (top → bottom): `0 <= bottom.y - top.bottom <= 16 px` and horizontal shared-edge overlap `>= 85%` of the shorter width.
- **Resolution & alignment across full group:**
  - `min(edgeLength) / max(edgeLength) >= 0.85` (heights for horizontal spans, widths for vertical spans).
  - Common cross-axis overlap across **all** members `>= 85%` of the shortest cross-axis edge (prevents drift across 3+ monitor chains).
- **Grouping:** Enumerate contiguous straight runs of `2+` displays, including valid sub-runs (so 3 aligned 1080p screens expose the triple and both adjacent pairs). Exclude any candidate whose union bounding box overlaps the interior of a non-member display. Sort by descending member count, then physical position and ID.
- **`SpanGroup` contract:**
  - `id`: `span:<canonical sorted monitor IDs>`
  - `monitorIds`: member IDs in physical left-to-right (or top-to-bottom) order
  - `bounds: Rect`: union bounding box in physical pixels
  - `axis`: `"horizontal" | "vertical"`
  - `orientation`: member `Orientation`
  - `label`: e.g. `"Display 1 + Display 2"` (in physical order)
  - `ratio`: human label preferring familiar conventions within 4% (`21:9`, `32:9`, `48:9`, and reciprocals), else reduced ratio
  - `ratioQuery`: optional provider hint (`"32x9"`, `"48x9"`, `"21x9"`, etc.)

## 2. Discovery, API Quirks & Scoring (`suggest.rs`, `library.rs`, `lib.rs`)

- **Cover scoring & Match Ratio:**
  - Target `bounds` width & height.
  - **Match ratio** keeps items with `kept >= 0.90` and `min(srcW / targetW, srcH / targetH) >= 0.80`.
  - Rank **native-or-larger** candidates (`srcW >= targetW && srcH >= targetH`) first, then cover score (`kept`), then provider order. On `3840×1080`, `5120×1440` and `3840×1080` rank ahead of `3200×900`, while `3200×900` stays discoverable.
  - Turning Match ratio off exposes broader results with crop/upscaling badges; manual application of local items with poor fit stays allowed.
- **Global post-filter bottleneck fix (`lib.rs`):**
  - Replace the hard `(item_ratio / ratio).ln().abs() < 0.12` drop on Wikimedia/CMA/Pixabay (which drops almost everything narrower than `3.15:1` for `32:9` targets) with graceful widening + `suggest::score` ranking so true `32:9`/`21:9` items surface first and high-res `16:9` cover-crop candidates fill in below when widened.
- **Per-source query improvements (`library.rs`):**
  - **Wallhaven:** Tiered comma-separated `ratios` hints (e.g. `48x9,32x9` for 48:9; `32x9,32x10,21x9` for 32:9; `21x9` for 21:9) plus conservative `atleast` (80% floor, never combined with `resolutions`). Automatically broaden when a bucket is sparse.
  - **Wikimedia Commons:** Fix `fileh:>1080` bug (which excluded `3840×1080` and `2560×1080`!) to `fileh:>=1080` (or target-aware floor `>=720` when widening); for ultrawide/span (`ratio >= 2.1`) query `filew:>=2560` and bias empty/panoramic queries with `panorama`.
  - **Cleveland Museum of Art:** Fetch a larger batch (e.g. `limit=100`) and score/sort via `suggest::score`; show **Unknown fit** when dimensions are missing until probed.
  - **Pixabay Videos:** Cap `min_width` at `2560` (or `1920`) and `min_height` at `1080` for ultrawide/span targets so 4K `16:9` clips remain discoverable as crisp `cover`-cropped span videos; select best rendition before caching once.
  - **Local files & WebGL2 scenes:** Score local files from stored dimensions; WebGL2 scenes display **Adaptive** and render against full span geometry.
- **Pagination & race safety:** Keep pagination driven by provider responses (so filtered pages can still **Load more**) and include selected target ID + bounds in request invalidation.

## 3. Static Multi-Monitor Spanning (`src-tauri/src/desktop/`, `src-tauri/src/span.rs`)

- **Why not Windows `DWPOS_SPAN`?** `IDesktopWallpaper::SetPosition` is system-wide. `DWPOS_SPAN` stretches one image across *all* monitors, breaking subsets (e.g. 2 landscape + 1 independent portrait).
- **Per-monitor cropped image slicing:**
  - Add `image = { version = "0.25", default-features = false, features = ["png", "jpeg", "webp", "bmp", "gif"] }` to `Cargo.toml` (reuses `image 0.25.10` + `png` already in `Cargo.lock`).
  - Decode once in Rust. Do **not** allocate a full `U_w × U_h` intermediate bitmap; map each monitor's union-local rect `(mx_i, my_i, w_i, h_i)` directly into source image space for `Fit::Cover`, `Fit::Fill`, and `Fit::Contain` (shared matte color `#0e1013` + composited intersection).
  - Stage all sliced tile PNGs/JPEGs into `$APPCACHE/slices/<generation>/` before applying any monitor.
  - Apply via per-monitor `IDesktopWallpaper::SetWallpaper(device_path, slice_path)` keeping `DWPOS_FILL` (check current position mode; do not clobber unrelated monitors). Capture prior per-monitor paths for rollback and retain active tile generations referenced by Windows.

## 4. Live Video & WebGL2 Spanning (`src-tauri/src/live.rs`, `src/live/`)

- **Why per-monitor cropped windows (Option B) over one giant `WS_CHILD` window (Option A):**
  - On Windows `WorkerW`, a single `WS_CHILD` WebView2 window picks a single `RasterizationScale`, breaking mixed-DPI setups (100% + 125%/150%), bleeding behind excluded non-member monitors, and preventing independent per-monitor lifecycle/recovery.
- **Per-monitor cropped windows managed as one live session:**
  - Pin one live window per member monitor at its exact physical `Rect` (existing `live.rs` pinning), passing `spanX`, `spanY`, `spanW`, `spanH`, `monW`, `monH`, `spanEpochMs`, and `sessionGen` in the query params.
  - **WebGL2 Scenes (`src/live/scenes.ts`):** Pass `u_span_offset` (flipping top-down OS `y` to bottom-up WebGL `gl_FragCoord.y`: `spanYOffset = union_h - (my_i + h_i)`) and `u_span_res`, and compute elapsed time from shared wall-clock `(Date.now() - spanEpochMs) / 1000.0` → **0 ms drift**, zero extra decoder cost.
  - **Videos (`src/live/live.ts`):** One shared loopback media route; size `<video>` to union physical pixels normalized by `window.devicePixelRatio` inside an `overflow: hidden` monitor viewport offset by `(-mx_i / dpr, -my_i / dpr)`. Sync playback across members using the shared `spanEpochMs` clock (and `BroadcastChannel` / periodic drift correction nudging `playbackRate` or seeking if `|drift| > 40ms`).
  - Stage windows as a batch, guard recovery with a session generation counter so stale callbacks cannot resurrect old sessions, and close all members together on teardown/split.

## 5. Persistence, Ownership & Drafting-Sheet UI (`config.rs`, `lib.rs`, `src/main.ts`)

- Add defaulted `spanAssignments: HashMap<String, SpanAssignment>` in `config.rs` (backward-compatible with existing `config.json`).
- **Single-ownership rule:** Each display belongs to at most one active span OR one individual assignment.
  - Applying a span replaces member individual assignments and dissolves intersecting spans (preserving underlying fallback wallpapers).
  - Applying to an individual member or clicking **Split span** dissolves the span and restores captured fallback wallpapers on the other members.
  - On startup/hot-unplug: revalidate member IDs + compatibility; rebuild if geometry shifted while still compatible; suspend & retain assignment if disconnected/rotated/incompatible.
  - Single **Current wallpaper** and single **Recent** entry per span apply (extend Recent with optional `targetKind` / `targetId`, keeping legacy entries readable).
- **Drafting-sheet UI (`DESIGN.md`):**
  - Keyboard-focusable **Span displays** bracket on compatible seams (if multiple candidates share a seam, allow choosing the pair or full run).
  - Selecting a span redlines its bounding elevation with combined dimensions on free sides and shows one continuous preview clipped through member rectangles (graphite grid visible in gaps).
  - Inspector shows `Display 1 + Display 2`, combined resolution & ratio in IBM Plex Mono, **Apply to N displays**, and **Split span**. Inspecting a spanned member shows `Part of Display 1 + Display 2` and **Apply to Display N and split span**.
