---
tags: [ticket, feature]
issue: 4
owner: Sonnet
reviewer: Sol
---
# 12 Current wallpaper and recent log (GH #4)

**Done when:** `Config` stores `Assignment.applied_at` and capped/deduplicated `recent: Vec<RecentEntry>` (max 50); backend exposes `get_recent`, `remove_recent`, `clear_recent`, allows known recent local files on re-apply, and emits `wallpaper://changed`; Inspector always displays a crisp **Current wallpaper** readout card for the selected display (distinct from preview, with "Back to current") following `DESIGN.md` & Impeccable; Library adds a **Recent** tab with relative time, display badge, fit score, crop hatching, preview, re-apply, remove, and clear.
