---
tags: [ticket]
---
# 08 Release + install

**Done when:** NSIS installer via tauri build, git tag v0.1.0, GitHub release, install locally.

## Notes
- Release build: NSIS installer 2.54 MiB, exe 5.7 MiB (LTO, opt-level s, strip).
- Installed silently for current user → `%LOCALAPPDATA%\Parallax\parallax.exe`.
- UIA smoke test (WebView2 a11y tree): app detected 3 displays (1920×1200, 1920×1080, 1080×1920 portrait); applied Aurora live scene to the portrait display; screenshot confirmed it renders at 9:16; Win32 check confirmed the live window is a child of Progman's WorkerW (24H2+ layout). RSS ≈ 60 MB.
- CI: `.github/workflows/release.yml` builds Windows/macOS/Linux on `v*` tags via tauri-action.
