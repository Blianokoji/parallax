---
tags: [ticket, feature]
issue: 11
owner: Opus
reviewer: Neon
---
# 14 Ultrawide & multi-screen wallpaper spanning (GH #11)

**Done when:** Parallax automatically detects compatible adjacent monitors (`SpanGroup` in `monitors.rs`), lets the user span them from the drafting-sheet monitor map (**Span displays** bracket + redlined bounding elevation + **Apply to N displays** / **Split span** in Inspector), discovers and ranks native-or-larger and near-ratio ultrawide wallpapers across all sources (fixing Wikimedia `fileh:>=1080` and the `0.12` global filter bottleneck), composes per-monitor sliced static wallpapers in Rust via `image` keeping `DWPOS_FILL` globally, runs synchronized per-monitor cropped live videos and WebGL2 scenes as one live session, and persists/restores/splits `spanAssignments` cleanly with rollback and single-entry Recent history.

See [[Ultrawide spanning]] (Sol spec + Hydrogen research).
