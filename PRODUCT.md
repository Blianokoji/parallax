# Product

<!-- impeccable:product-schema 1 -->

## Platform

web (Tauri 2 desktop webview; Windows first, macOS/Linux best effort)

## Stack
Rust (Tauri 2) core + vanilla TypeScript/Vite UI, no framework. Chosen by the lead; user asked for Rust and OS-agnostic.

## Users
Multi-monitor power users with mixed landscape and portrait screens (the owner's own setup is the reference), who tune their desk setup and care how each screen looks.

## Product Purpose
Give every connected screen a wallpaper that fits it: detect each display's ratio and orientation, suggest matching wallpapers, preview them in place, and apply static or live wallpapers per screen. Success = a portrait screen gets a portrait-composed wallpaper in under a minute without cropping surprises.

## Positioning
Ratio-aware per-screen curation with an accurate map of the real monitor layout; live wallpapers (video and adaptive generative scenes) work on portrait screens too.

## Operating Context
Opened occasionally to change wallpapers, then lives in the tray while live wallpapers run behind desktop icons. Used on a desktop with several displays, often at different DPI scales.

## Capabilities and Constraints
- Sources: Wallhaven (no key, SFW only), local images/videos, built-in WebGL scenes.
- Static wallpapers persist in the OS; live wallpapers need the app running (tray).
- Fit modes: cover / contain / fill.
- Undecided: playlists/rotation, audio-reactive scenes, spanning one image across screens.

## Brand Commitments
Name: Parallax. No other binding visual constraints (delegated to the lead).
