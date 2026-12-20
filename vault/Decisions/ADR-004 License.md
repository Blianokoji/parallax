---
tags: [decision, adr, legal]
date: 2026-12-20
status: accepted
---
# ADR-004 · Repository License & Contributor Grant

## Context
Parallax was initially scaffolded under the permissive `MIT` license (`LICENSE` and `src-tauri/Cargo.toml`). The author (`Blianokoji`) wants Parallax to remain source-available so developers can inspect the code, fork it, and submit pull requests, while **preventing third parties from stealing, rebranding, bundling, or reselling the IP commercially**.

## Options Evaluated (Hydrogen Research)
| License | Commercial / Rebrand Protection | PRs & Viewing | Verdict |
|---|---|---|---|
| **PolyForm Noncommercial 1.0.0** (`PolyForm-Noncommercial-1.0.0`) | **Permanent.** Forbids all commercial use, reselling, monetization, or commercial rebranding. Free for personal/noncommercial use. | Allowed (fork, view, modify, PR). | **Chosen.** Only standard license that permanently blocks commercial theft while keeping personal use free. |
| **FSL-1.1-MIT / FSL-1.1-ALv2** | Temporary (converts to MIT/Apache-2.0 after 2 years). | Allowed. | Rejected: 2-year-old releases become legally resellable. |
| **BUSL-1.1** | Temporary (up to 4 years); awkward for desktop apps without an Additional Use Grant. | Allowed. | Rejected: temporary and server-oriented. |
| **GNU AGPL-3.0** | Does not stop commercial rebranding or selling (only requires source disclosure). | Allowed. | Rejected: still permits paid rebranded clones. |

## Decision
1. Replace `LICENSE` with the verbatim **PolyForm Noncommercial 1.0.0** license text naming `Blianokoji` as licensor.
2. Update `src-tauri/Cargo.toml` to `license = "PolyForm-Noncommercial-1.0.0"` and document the source-available noncommercial license clearly in `README.md` (since GitHub's `licensee` displays *"View license"* rather than an OSI badge).
3. Add `CONTRIBUTING.md` containing a lightweight, plain-English **Contributor License Agreement (Inbound IP Grant)**—not merely a DCO—so contributors retain copyright to their contributions while granting `Blianokoji` a perpetual, worldwide, irrevocable, royalty-free, sublicensable license to distribute and relicense contributions under `PolyForm-Noncommercial-1.0.0` or any future commercial/proprietary license.
