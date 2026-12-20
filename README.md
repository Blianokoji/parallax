# Parallax

A fast, small (Rust + Tauri 2) wallpaper engine for multi-monitor desks with mixed **portrait and landscape** screens.

- **Sees your real layout.** Every display is drawn to scale in its actual arrangement, with its resolution, aspect ratio and orientation.
- **Spans ultrawide setups.** Matching adjacent displays (two 1920×1080 panels as one 32:9 strip, say) can share one image, video or scene, while other displays keep their own.
- **Suggests what fits.** The library (Wallhaven, your own files, built-in live scenes) is filtered to the selected screen's ratio and scored by how much of each image survives a fill-crop. Hatching shows exactly what would be cut.
- **Static or live, per screen.** Images are set through the OS so they persist. Videos (MP4/WebM) and generative WebGL scenes run behind the desktop icons, and they recompose for portrait screens.
- **Preview before you apply.** Click to preview on the map and in the inspector, then choose Fill / Fit / Stretch. Double-click or press Shift+Enter to apply.
- **Stays out of the way.** Closing the window keeps live wallpapers running from the tray. Assignments are restored on launch.

## Platform support

| | Windows 10/11 | macOS | Linux |
|---|---|---|---|
| Display detection, library, preview | ✅ | ✅ | ✅ |
| Per-monitor static wallpaper | ✅ (IDesktopWallpaper) | ⏳ | ⏳ |
| Live wallpaper behind icons | ✅ (WorkerW, incl. 24H2+) | ⚠️ borderless window | ⚠️ borderless window |

The OS-specific code is isolated in `src-tauri/src/desktop/`. Adding a backend means implementing three functions.

## Develop

```sh
npm install
npm run tauri dev      # app with hot reload
npm run dev            # UI only, in a browser, with a mock fixture
cargo test --manifest-path src-tauri/Cargo.toml
npm run tauri build    # installer in src-tauri/target/release/bundle
```

## Layout

- `src-tauri/src/`: `monitors` (ratio/orientation), `suggest` (fit score), `library` (Wallhaven + local), `config` (persisted assignments), `live` (live windows), `desktop/` (OS integration)
- `src/`: UI (`main.ts`), live renderer (`live/`: scenes + video host for `live.html`)
- `vault/`: Obsidian vault with the spec, ADRs, tickets and daily logs. Open the folder as a vault in Obsidian.
- `PRODUCT.md`, `DESIGN.md`: product and design system records

Wallpapers from [Wallhaven](https://wallhaven.cc) belong to their creators. Parallax only downloads SFW images from `w.wallhaven.cc`.

## License & contributing

Parallax is **source-available** under the [PolyForm Noncommercial License 1.0.0](LICENSE) (`PolyForm-Noncommercial-1.0.0`). It is not an OSI-approved open-source license, so GitHub's sidebar shows "View license" rather than a license badge.

- **Allowed:** reading the code, personal and other noncommercial use, forking, modifying, and sending pull requests.
- **Not allowed:** any commercial use, including selling or reselling Parallax, rebranding it, or bundling it into a commercial product.

Contributions are welcome. Before opening a pull request, read [CONTRIBUTING.md](CONTRIBUTING.md): it covers setup and checks, and includes the contributor license grant that every pull request is submitted under.
