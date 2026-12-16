---
tags: [parallax, spec]
status: ready-for-agent
---
# Spec — Parallax v0.1

## Problem Statement
People with several monitors in mixed orientations (landscape + portrait) can't easily give each screen a wallpaper that fits it, and live wallpapers usually assume one landscape screen.

## Solution
A desktop app that shows a scaled map of the real monitor layout, suggests wallpapers that match each screen's aspect ratio and orientation, previews them in place, and applies static or live wallpapers per screen.

## User Stories
1. As a multi-monitor user, I want to see my screens drawn to scale in their real arrangement, so I know which one I'm editing.
2. As a user with a portrait monitor, I want the app to detect its orientation and ratio, so suggestions fit it.
3. As a user, I want the library filtered to wallpapers matching the selected screen's ratio, so I don't get letterboxed images.
4. As a user, I want a fit score on each wallpaper, so I can judge how much will be cropped.
5. As a user, I want to preview a wallpaper on the selected screen in the map before applying.
6. As a user, I want to choose fill / fit / stretch, so I control cropping in the preview and the live renderer.
7. As a user, I want to apply a static image to one screen without changing the others.
8. As a user, I want to apply a live wallpaper (video or animated scene) to any screen, portrait or landscape.
9. As a user, I want to import my own images and videos.
10. As a user, I want my assignments restored when the app starts, and live wallpapers to keep running when I close the window (tray).
11. As a user, I want to clear a screen's live wallpaper.
12. As a user, I want the app to work on Windows first and degrade honestly elsewhere.

## Seams (test at the highest point)
- **Rust `suggest::score(item_w, item_h, screen_w, screen_h) -> f32`** — pure, unit tested.
- **Rust `monitors::describe(...)`** — pure conversion from raw monitor to `Monitor` (orientation, ratio label), unit tested.
- **Rust `library::parse_wallhaven(json)`** — pure parse, unit tested on a fixture.
- **`desktop` module (Sol)**:
  - `pub fn set_static_wallpaper(rect: Rect, path: &Path) -> Result<(), String>`
  - `pub fn pin_behind_icons(window: &tauri::WebviewWindow, rect: Rect) -> Result<(), String>`
  - `Rect { x: i32, y: i32, width: u32, height: u32 }` in physical virtual-screen pixels.
- **Live renderer (Neon)**: `live.html?kind=scene&id=<id>&fit=cover` or `kind=video&src=<asset-url>&fit=cover`; TS API `mountScene(canvas, id) -> { dispose() }` and `SCENES` metadata in `src/live/scenes.ts`.

## Out of scope (v0.1)
Audio-reactive scenes, playlists/rotation, workshop/marketplace, spanning one image across monitors, macOS/Linux live wallpapers.
