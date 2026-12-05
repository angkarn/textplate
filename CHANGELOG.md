# Changelog

## Unreleased

### Changed
- Text layout uses [Parley](https://github.com/linebender/parley) instead of cosmic-text; glyphs
  are still drawn with swash. Output looks the same, with these differences:
  - Thai, Lao, Khmer, Myanmar and CJK text wraps between words (dictionary-based, the new
    default `complex-scripts` feature) instead of between arbitrary glyphs.
  - A line that mixes fonts or sizes is as tall as all of its spans placed on one baseline (as in
    CSS), so such a line can be taller than before and report an overflow in a box it used to fit.
- The minimum supported Rust version is 1.96 (was 1.89).
- `ttf-parser` and `fontdb` are no longer dependencies (`ttf-parser` is unmaintained,
  RUSTSEC-2026-0192).

## v0.1.0

First release as **textplate**, a rewrite of rust-text-draw with a new API and template format.
Older templates and the old `draw_text` function are not compatible.

### Template format
- Nodes have a `type`: `box`, `text`, `image`, or any custom element type.
- Readable field names (`align`, `valign`, `size`, `padding`, `children`, ...).
- Lengths in px, `%` of the parent, `vw` / `vh` of the canvas.
- Colors as `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`, so text and fills can be transparent.
- `{{placeholders}}` are parsed once and filled at render time. Values cannot break the template.
- Unknown fields and invalid values are errors that include the node path.

### Rendering
- Boxes: fill, border and anti-aliased rounded corners.
- Text: spans with their own font/size/color/line height, `justify`, `wrap: none | word | glyph`,
  `fit: "shrink"` with `min_size`. Overflows are reported in `Report` (or are errors with `strict`).
- Images from `Assets`, with `contain`, `cover` and `fill`.
- Custom elements through the `Element` trait (e.g. QR codes from qrgen).
- Correct straight-alpha source-over blending.

### API
- `Fonts` with aliases (the first font is the default; all fonts take part in fallback).
- `Renderer` is `Send + Sync` and keeps per-thread font and glyph caches.
- No file system access and no panics on bad input: everything returns `textplate::Error`.
- Builds for `wasm32-unknown-unknown` and `wasm32-wasip1`.
