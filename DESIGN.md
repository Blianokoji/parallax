# Parallax — Design

World: **drafting sheet**. The app is a technical drawing of the user's desk: the monitor layout is an elevation drawing on a faint 16/64px grid, the selected display is *redlined* with dimension lines in physical pixels, and library cards hatch the regions a Fill (cover) crop would cut for that display. Wallpapers are the only colour; chrome stays graphite.

Mode: Operate. Dark because the use scene is a desk at evening and the content is imagery.

## Tokens (src/styles.css :root)
| Token | Value | Use |
|---|---|---|
| ground | #0e1013 | drawing area, inputs |
| panel / raise | #12151a / #191d23 | library + inspector / selected controls |
| line / line-2 | #242930 / #343a43 | hairlines / control borders |
| ink / ink-2 / ink-3 | #e7e9ed / #a7aeb9 / #828a97 | text tiers (all ≥4.5:1 on panel) |
| red | #ff5b3a | redline: selection, preview, dimension lines, crop hatching, focus ring |
| live | #5fe0a4 | live-wallpaper running / success |
| radius | 3px (2px on drawn screens) | drafting crisp |

## Type
IBM Plex Sans 400/500/600 for UI; IBM Plex Mono only for measurements (resolutions, ratios, fit %). Self-hosted via @fontsource.

## Signatures
- Dimension lines pick a free side so they never cross a neighbouring display.
- Crop hatching: diagonal red/graphite hatch + dashed cut line, computed per selected display.
- One authored motion: the redline draws around the display on apply (0.9s expo-out). Everything else ≤0.25s state transitions; reduced-motion honoured.
- Primary action is ink-filled (not red): red means *revision/selection*, never danger.

## Do not
Glass, gradients on chrome, coloured side borders, emoji icons, kickers above headings, modal dialogs for apply.
