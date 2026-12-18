---
tags: [ticket, bug]
issue: 3
owner: Sol
reviewer: Sonnet
---
# 11 Reboot and poweroff persistence (GH #3)

**Done when:** `tauri-plugin-autostart` registers OS-agnostic login startup with `--autostart` (plus UI/tray toggle); `--autostart` stays hidden in tray; resilient startup reconcile loop retries up to ~30s for `desktop_ready()` and restores live + static wallpapers with file logging; Windows uses EDID-backed stable monitor IDs (`IDesktopWallpaper::GetMonitorDevicePathAt`) with automatic migration of legacy `\\.\DISPLAYn` config keys; `config.rs` calls `File::sync_all()` before atomic rename.
