---
tags: [ticket]
---
# 07 Design polish + critique

**Done when:** impeccable critique/audit pass; states (loading/empty/error); keyboard + focus.

## Notes
- Impeccable: PRODUCT.md written after 1 interview round (user: power users, keep name, direction delegated). concept-seed roll assigned candidate 6 of 7 → *technical drafting sheet*; borrowed hatch-density idea from challenger "exposure record". Recorded in DESIGN.md.
- Verified in browser (mock fixture) at 1320×860: landscape + portrait selection, preview, scenes tab, apply flow.
- Fixed: Fit legend breaking segmented grid; vertical dimension overlapping neighbour (free-side logic); card footer overflow on portrait cards (container query); WebGL context leak (dispose now loses context; was exhausting the 16-context limit).
