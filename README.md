# Koma

<p align="left">
  <a href="https://github.com/nylxiperia/koma/releases"><img src="https://img.shields.io/github/v/release/nylxiperia/koma?style=flat-square&label=release" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/nylxiperia/koma?style=flat-square&label=license" alt="License"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?style=flat-square" alt="Platform: Windows x64">
  <img src="https://img.shields.io/badge/built%20with-Rust%20%2B%20GPUI-black?style=flat-square" alt="Built with Rust + GPUI">
</p>

A fast, minimalist, Windows-native comic & manga reader built with **Rust** and **GPUI 0.3**.

Quiet editorial typography, GPU-accelerated rendering, and responsive reading across local libraries and Venera-compatible `.js` manga sources — keeping artwork at center stage without visual clutter.

## Highlights

- **Editorial UI & Themes**: Rounded-paper layout with **Default (Monochrome)** and **Flexoki** themes (instant Light / Dark switching), live-preview system font selector, and scalable typography.
- **Fluid Reading**: Paged and Continuous (Horizontal & Vertical) modes, global & per-comic **LTR / RTL** direction, chapter navigation, reading history, jump-to-page thumbnail sidebar, and native decoding for JPEG, PNG, WebP, GIF, BMP, AVIF, and JPEG XL (`.jxl`) from folders, `.zip`/`.cbz`, and `.7z`/`.cb7` archives.
- **Venera `.js` Source Ecosystem**: Sandboxed QuickJS runtime for remote catalogs and local `.js` source scripts, Windows DPAPI-encrypted credentials/cookies, cloud & per-source local favorites, standalone favorite-page gallery, and offline chapter downloads.
- **Fast Caching & Polite Networking**: Two-layer RAM + SQLite/BLAKE3 disk cache (1 GiB LRU), priority media scheduler (`Active Page` > `Thumbnails` > `Prefetch`) with instant cancellation, and per-host concurrency limits with `429`/`Retry-After` backoff.

## Download & Install

Grab the latest Windows installer (`Koma-Setup-<version>.exe`) from [Releases](https://github.com/nylxiperia/koma/releases).

- Per-user install to `%LOCALAPPDATA%\Programs\Koma` (no admin rights required).
- User data (`config/`, `data/`, `cache/`) lives under `%LOCALAPPDATA%\Koma`.

## Building from Source (Windows x64)

Requires Rust (`x86_64-pc-windows-gnullvm`, edition 2024), `clang` (LLVM/MinGW UCRT), `nasm`, `libclang.dll` (`LIBCLANG_PATH`), [`just`](https://github.com/casey/just), and [`cargo-nextest`](https://nexte.st/) (optional: [Inno Setup 7](https://jrsoftware.org/isinfo.php) for installer packaging).

```powershell
just run         # Dev build & run (builds tools/fxc_shim.exe automatically)
just clippy      # Lint with -D warnings
just test        # Run workspace tests via cargo-nextest
just smoke       # Real GPU window smoke test (just smoke-shot for PNG capture)
just package     # Build Windows installer (just install to install locally)
```

## Architecture

Acyclic Cargo workspace (`koma-app` → `koma-source-js` / `koma-storage` / `koma-imaging` → `koma-core`):

| Crate | Responsibility |
| --- | --- |
| `koma-core` | Domain models, configuration, reading state machine, source traits |
| `koma-storage` | SQLite WAL library & download DB, archive reader, BLAKE3 disk cache |
| `koma-imaging` | Multi-format BGRA8 image decoding, thumbnail resizing, RAM cache |
| `koma-source-js` | Sandboxed `rquickjs` Venera JS engine, catalog fetcher, HTTP/cookie bridge |
| `koma-app` | GPUI 0.3 Windows-native UI, priority media scheduler, DPAPI storage |

## Disclaimer

Koma is a reader client and does not bundle, host, or distribute any copyrighted manga content or third-party source scripts. Users are responsible for the local files and third-party scripts they choose to load.

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (`GPL-3.0-or-later`). Releases up to `v0.3.4` remain available under the MIT License.
