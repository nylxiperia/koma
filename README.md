# Koma

A fast, minimalist, Windows-native comic & manga reader built with **Rust** and **GPUI 0.3**.

## Design & Goals
- **Rounded Academic Paper (圆角论文风)** — Strictly monochrome Light / Dark paper-and-ink UI with generous whitespace, quiet Booktabs rules, and compact pill controls so artwork always takes center stage.
- **Focused Feature Set** — 4 orthogonal reading modes (Horizontal/Vertical × Paged/Continuous), favorite comics library, favorite individual page gallery, offline downloads, and planned compatibility with Venera `.js` comic sources.
- **Clean Architecture** — Strict single-direction Cargo workspace (`koma-app` → `koma-storage` / `koma-imaging` → `koma-core`). See [ARCHITECTURE.md](ARCHITECTURE.md) for crate boundaries and milestones.

## Quick Start (Windows)

```powershell
# Build the tiny HLSL compiler shim wrapping system D3DCompiler_47.dll (once)
just shim

# Run the app
just run

# Run tests, strict clippy, and two-frame GPU smoke check
just test
just clippy
just smoke
```

## License

MIT
