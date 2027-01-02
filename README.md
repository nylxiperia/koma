# Koma

<p align="left">
  <a href="https://github.com/nylxiperia/koma/releases"><img src="https://img.shields.io/github/v/release/nylxiperia/koma?style=flat-square&label=release" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/nylxiperia/koma?style=flat-square" alt="License"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Platform: Windows x64">
  <img src="https://img.shields.io/badge/built%20with-Rust%20%2B%20GPUI-black?style=flat-square" alt="Built with Rust + GPUI">
</p>

A fast, minimalist, Windows-native comic & manga reader built with **Rust** and **GPUI 0.3**.

Koma focuses on quiet editorial typography, GPU-accelerated rendering, and responsive reading across both local comic libraries and Venera-compatible `.js` manga sources — keeping artwork at center stage without visual clutter.

---

## Features

- **Editorial Paper Aesthetic & Themes**
  - Clean rounded-paper interface with **Default (Monochrome)** and **Flexoki** themes, both sharing instant Light / Dark switching.
  - Custom UI font selector (with live system font previews & search) and scalable typography.
- **Smooth Reading Experience**
  - Paged and Continuous (Horizontal & Vertical) reading modes with global & per-comic **LTR / RTL** reading direction switching, topbar chapter navigation (`上一章` / `下一章`), and 3-zone paged tap navigation.
  - Dedicated **History** tab (`历史`) preserving reading progress, titles, and covers across restarts, alongside persisted last active tab, manga source, window size and maximized state.
  - Independent, opaque page thumbnail sidebar with direct page jumping and decoupled scrolling.
  - Custom draggable overlay scrollbars and unified non-click-through list popovers.
  - Decodes JPEG, PNG, WebP, GIF, BMP, AVIF, and JPEG XL (`.jxl`) natively, plus local folders, `.zip`/`.cbz`, and `.7z`/`.cb7` archives.
- **Venera `.js` Source Ecosystem**
  - Embedded QuickJS (`rquickjs`) runtime with OXC AST transforms for Venera-compatible comic source scripts.
  - Multi-repository catalog browser (user-added remote catalogs and local `.js` imports) with drag-and-drop source ordering and provenance verification.
  - Account login/logout with **Windows DPAPI** credential encryption at rest, cloud favorites synchronization (including multi-folder creation, selection, and deletion), and offline chapter downloads.
  - Per-source local favorites for scripts without native favorites. Sources with cloud favorites keep using their own accounts and folders.
  - Standalone favorite-page gallery saved directly as readable local image files.
- **Fast Two-Layer Caching, Resilient Networking & Priority Scheduling**
  - L1 `moka` decoded RAM cache + L2 lock-free `papaya`-indexed SQLite/BLAKE3 disk cache (default 1 GiB LRU, batched write-behind actor), plus TTL metadata caching with single-flight coalescing.
  - Polite per-host HTTP connection pooling, API/media lane concurrency limits, `429`/`Retry-After` cooldown backoff with automatic prefetch suppression, and DPAPI-encrypted persistent cookies.
  - Three-tier priority media scheduler (`Active Page` > `Visible Thumbnails/Covers` > `Prefetch`) with `CancellationToken` instant cancellation and decoupled I/O vs CPU concurrency permits.

---

## Download & Install

Grab the latest Windows installer (`Koma-Setup-<version>.exe`) from the [Releases](https://github.com/nylxiperia/koma/releases) page.

- Installs per-user to `%LOCALAPPDATA%\Programs\Koma` (no administrator privileges required).
- User data (`config/`, `data/`, `cache/`) is stored cleanly under `%LOCALAPPDATA%\Koma`.

---

## Building from Source (Windows x64)

### Prerequisites
- Rust toolchain (`x86_64-pc-windows-gnullvm`, edition 2024)
- `clang` (LLVM/MinGW UCRT), `nasm` (for `avif-decode`), and `libclang.dll` (`LIBCLANG_PATH`, defaulting to `%LOCALAPPDATA%\libclang` in `justfile`)
- [`just`](https://github.com/casey/just) and [`cargo-nextest`](https://nexte.st/)
- Optional: [Inno Setup 7](https://jrsoftware.org/isinfo.php) (`iscc`) for building the Windows installer

### Common Commands

```powershell
# Run in dev mode (automatically builds tools/fxc_shim.exe on first run)
just run

# Quality checks & tests
just clippy
just test

# Real GPU window smoke test (and optional PNG screenshot capture)
just smoke
just smoke-shot

# Build release installer & install locally
just package
just install
```

---

## Architecture

Koma uses a strict acyclic Cargo workspace (`koma-app` → `koma-source-js` / `koma-storage` / `koma-imaging` → `koma-core`):

| Crate | Responsibility |
| --- | --- |
| `koma-core` | Domain models, configuration, reading state machine, source traits |
| `koma-storage` | SQLite WAL library & download DB, local folder/archive reader, lock-free `DiskCache` |
| `koma-imaging` | Multi-format BGRA8 image decoding, high-quality thumbnail resizing, L1 `moka` cache |
| `koma-source-js` | Sandboxed `rquickjs` Venera JS engine, catalog fetcher, HTTP/cookie bridge |
| `koma-app` | GPUI 0.3 Windows-native UI, priority media scheduler, DPAPI credential storage |

---

## Disclaimer

Koma is a reader client and does not bundle, host, or distribute any copyrighted manga content or third-party source scripts. Users are responsible for the local files and third-party scripts they choose to load.

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (`GPL-3.0-or-later`). Releases up to `v0.3.4` remain available under the MIT License.
