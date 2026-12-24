# Koma Architecture

Koma is a Windows-native, GPU-accelerated manga & comic reader built with Rust and GPUI 0.3.
This document defines hard architectural boundaries to keep the codebase clean, fast to compile, and easy to evolve.

## 1. Crate Topology (Strict DAG)

```text
koma-app  (GPUI 0.3 UI, theme, typography, router, reader viewport, input)
  ├──▶ koma-imaging  (image decoding, SIMD thumbnails, bounded memory cache, prefetch)
  ├──▶ koma-storage  (config persistence, SQLite WAL library/favorites/progress, local archive sources)
  ├──▶ koma-source-js [M4] (Venera .js source runtime via QuickJS-ng, network, HTML parser, downloads)
  └──▶ koma-core     (pure domain models, ComicSource / PageProvider traits, reader state machine, config)
```

### Hard Dependency Rules
1. **`koma-core` MUST have zero UI (`gpui`), database, filesystem, or network dependencies.** It contains only pure domain types, traits, config schemas, and pure state machines so every core rule can be unit-tested in milliseconds.
2. **Sibling infrastructure crates (`koma-storage`, `koma-imaging`, future `koma-source-js`) MUST NOT depend on `koma-app` or on each other.** They communicate only through types and traits defined in `koma-core`.
3. **`koma-app` owns all GPUI entities, views, styling, and input handling**, and delegates all IO, decoding, persistence, and source execution to the lower crates via explicit async commands.
4. **No silent error swallowing and no panics in production paths.** Workspace lints deny `unwrap_used`, `expect_used`, and `unsafe_code` (if an explicit low-level FFI or SIMD bridge ever needs `unsafe`, it must be isolated to a single audited function with `#[allow(unsafe_code)]` and a `// SAFETY:` comment).

## 2. Rounded Academic Paper (圆角论文风)

Keep the interface strictly monochrome and free of redundant labels so artwork takes priority. The 36 px titlebar, navigation rail, and content area share one continuous sheet of white or matte black paper. Drag the rail divider to resize it from 136 to 320 px (168 px by default). Collapsing fixes the rail at 48 px and preserves the expanded width. Omit the rail header to keep icons vertically aligned. Preserve native Windows dragging and caption controls.

- **Page layout** — Center a column up to 600 px wide within generous margins. Separate sections with quiet typography, whitespace, and Booktabs hairlines; omit redundant page titles, section numbers, and English kickers. Leave individual rows unruled.
- **Typography** — Persist the user's base size and UI family. With the default system UI, prefer an installed serif for headings and monospace for tabular numeric values.
- **Controls** — Keep content canvases free of toolbar buttons. Right-click blank space, a cover, a chapter row, or the reading canvas for contextual actions. Use 28 px navigation pills and right-aligned 26 px settings controls. Float menus and the font list above the page without reflow, dismissing them on outside press, page scroll, Escape, or navigation.

- **Reading modes (2×2 orthogonal matrix)**:
  - Horizontal Paged (LTR)
  - Horizontal Continuous (LTR)
  - Vertical Paged
  - Vertical Continuous (Webtoon / strip)
- **Unified source abstraction**: Local folders/archives, offline downloads, and M4 Venera `.js` sources all produce the same `ComicSummary` / `ComicDetail` / `Chapter` / `PageRef` models so the reader viewport never branches on source origin.

## 3. Windows Toolchain Note (`x86_64-pc-windows-gnullvm`)

`gpui_renderer_d3d11` requires an `fxc.exe`-compatible HLSL compiler at build time.
To avoid installing multi-GB Visual Studio / Windows SDK packages, `tools/fxc_shim.c` wraps Windows' built-in `C:\Windows\System32\D3DCompiler_47.dll` (`D3DCompileFromFile`).
`.cargo/config.toml` points `GPUI_FXC_PATH` to `tools/fxc_shim.exe`. Run `just shim` once after a fresh clone before building.

## 4. Milestones

- **M1**: Workspace scaffold, lints, `fxc_shim`, `koma-core` domain + reader state machine + unit tests, `koma-storage` config persistence, minimal pure light/dark Sonora-inspired GPUI shell with custom font settings and route navigation.
- **M2**: Local folder + ZIP/CBZ/7z source implementation, `koma-imaging` decode/thumbnail/bounded-cache/prefetch pipeline, and all 4 reading modes with smooth zoom & keyboard/mouse controls.
- **M3**: SQLite WAL persistence for favorite comics, exact reading progress, and favorite individual pages (BLAKE3 deduplicated local gallery + jump-back).
- **M4**: `koma-source-js` Venera `.js` source runtime (explore/latest/category/search/comic/image hooks) and concurrent chapter download queue.
