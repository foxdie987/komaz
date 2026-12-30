# Komaz

A fast, lightweight, native comic, manga, PDF, and light novel reader for `CBZ`, `CBR`, `CB7`, `ZIP`, `RAR`, `7Z`, `PDF`, and `EPUB` files, built with Rust and [`egui`](https://github.com/emilk/egui).

Komaz is designed for distraction-free reading with a multi-threaded SIMD decode pipeline, a bounded display-resolution VRAM cache for smooth page turns, double-page spreads, right-to-left (RTL) manga layouts, and a built-in reflowable EPUB reader.

## Scope

Komaz is built around a simple goal: **open a comic, PDF, or book, render it fast, and stay out of your way.**

- **Lightweight & Native**: Built with Rust and `egui` for a small footprint, instant startup, and smooth page turns—no Electron, web runtime, or external DLL overhead.
- **Portable & Clean**: Runs as a single executable with in-memory decompression and portable settings stored beside the binary (`config/komaz_state.json`). No installer, no temp-folder extraction, and no leftover AppData clutter.
- **Reader First**: Your file manager already organizes your folders. Komaz focuses purely on the reading experience.

To keep the app fast, lean, and maintainable, the following are **intentional non-goals**:

- Built-in library managers, databases, or bookshelves
- Online readers, source scrapers, or downloaders
- Accounts, cloud sync, or telemetry
- Archive editors, metadata writers, or plugin systems

## Features

- **Comics, Manga & PDF**:
  - Opens `.cbz`, `.cbr`, `.cb7`, `.7z`, `.zip`, `.rar`, and `.pdf` files containing `JPG`, `JPEG`, `PNG`, `WebP`, `GIF`, or `BMP` images, with magic-byte format detection, `__MACOSX/` filtering, natural page sorting (`natord`), and `ComicInfo.xml` title metadata.
  - **Pure-Rust PDF Rendering**: Renders `.pdf` pages natively via `hayro` with zero external DLLs and automatically re-renders crisp vector detail when zooming in.
  - **Single, Double-Page & Vertical / Webtoon Layouts**: Switch seamlessly between 1-page, 2-page spreads (`D`), and a continuous **Vertical / Webtoon** strip view (`V`) with width-fitted decoding, seamless tall-strip texture tiling, configurable viewport width (`40%–100%`) and page gap (`0–24 px`), and zero-jump scroll compensation.
  - **LTR & RTL Support**: Flip reading direction for Western comics (Left-to-Right) or manga (Right-to-Left), updating both spread layout and navigation controls.
- **Reflowable EPUB & Light Novel Reader**:
  - Supports EPUB 2 & EPUB 3 books with OPF metadata, `nav.xhtml` / `toc.ncx` **Chapters** sidebar (auto-scrolling to the active chapter and dismissible with `Esc`), headings, styled paragraphs, blockquotes, scene-break rules, and illustrations.
  - **Smart Chapter Assembly & Numbering**: Automatically merges mid-chapter illustration inserts and split continuation files into their parent chapter, and excludes front/back matter (Cover, Prologue, Interlude, Epilogue, Color Illustrations, Bonus/Translator notes, Copyright, and publisher "About" pages) from chapter counts so real chapters display accurate `Ch. X / N` numbering.
  - **Smart 2-Column & 1-Column Layouts**: Defaults to a wide paginated 2-column book spread with a center gutter divider—automatically switching to a full-canvas **1-page view** for illustrations and returning to 2-column prose on the next turn—or toggle to continuous 1-column scrolling (`D`).
  - **Typography & Themes**: Switch between **Dark**, **Sepia**, and soft **Light** (`#f4f3f2`) themes, choose between **Sans** and **Georgia (Serif)** EPUB fonts (keeping UI chrome in sans-serif), and adjust font size (`12–36 pt`), line spacing (`1.2x–2.2x`), and column width (`800–1500 px`), with automatic reading-position anchoring on resize and OS fallback fonts (including lazy-loaded CJK support).
- **Smooth, Non-Blocking Performance**:
  - Multi-threaded decode pool (`2–6` workers) with SIMD Lanczos3 display-resolution downscaling (`fast_image_resize`), stale-job cancellation, and per-frame GPU upload pacing.
  - Bounded distance-evicting VRAM cache (up to 32 pages / 256 MiB) with dynamic forward prefetching, parallel ZIP/non-solid 7z reads, persistent streaming for large solid `.cb7`/`.cbr` archives, and persistent ZIP indexing for EPUB resources.
- **Distraction-Free UI & Navigation**:
  - Toggleable HUD with a hover-to-reveal `Show HUD` button, fullscreen mode, and an auto-hiding bottom page/chapter slider (with an **Always show** docked option that automatically clears out of the way when the EPUB Chapters sidebar is open).
  - Choose between **Click Zones** (default—left/right 35% to flip pages on comics & PDFs or scroll up/down ~85% screen in Vertical mode, outer side margins on EPUB prose to keep text selection unobstructed, and 25% side zones on full-page EPUB illustrations) or **Arrow Buttons** in Settings.
  - **Zoom & Pan**: Smooth zoom via `Ctrl + Scroll` (or toolbar `-` / `100%` / `+` buttons) with configurable sensitivity, plus clamped panning (`Ctrl + Mouse Drag` or `Mouse Drag`).
- **Flexible Opening & Portable Resume**:
  - Open files via the native file dialog, drag-and-drop onto the window, CLI arguments, or OS file associations ("Open with").
  - **Resume Reading**: Choose between a welcome-screen **Continue reading** prompt (showing the exact page, chapter number, or EPUB section name), automatic resume on startup, or completely disabled history—persisted portably in `<exe_dir>/config/komaz_state.json`.

## Controls & Shortcuts

| Action | Shortcut / Input |
| :--- | :--- |
| **Open File** | `Ctrl + O` or Drag & Drop onto window |
| **Next Page / Spread (or Scroll Down)** | `Space`, `PageDown`, `Right Arrow` (LTR), `Left Arrow` (RTL), or Click Right |
| **Previous Page / Spread (or Scroll Up)** | `Backspace`, `PageUp`, `Left Arrow` (LTR), `Right Arrow` (RTL), or Click Left |
| **Scroll Up / Down (Vertical Mode)** | `Up Arrow` / `Down Arrow` or Mouse Wheel |
| **First / Last Page (or Chapter)** | `Home` / `End` |
| **Toggle 1-Page / 2-Page (or 1-Col / 2-Col EPUB)** | `D` |
| **Toggle Vertical / Webtoon Mode** | `V` *(comics & PDF)* |
| **Toggle LTR / RTL Direction** | `M` *(paged comics & PDF)* |
| **Toggle Fullscreen** | `F` or `F11` |
| **Toggle HUD** | `H` |
| **Toggle Settings** | `Ctrl + ,` |
| **Toggle About & Hotkeys** | `F1` |
| **Zoom In / Out (or EPUB Font Size)** | `Ctrl + Mouse Wheel` |
| **Pan** | `Ctrl + Mouse Drag` *(or `Mouse Drag` in Settings)* |
| **Close Dialog / Chapters / Exit Fullscreen / Reset View (comics & PDF)** | `Esc` |

## Download

Download the latest Windows binary from the [GitHub Releases](https://github.com/foxdie987/komaz/releases/latest) page:

1. Download the `.zip` archive under **Assets**.
2. Extract `komaz.exe` to any folder.
3. Run `komaz.exe`, or drag and drop a comic, PDF, or EPUB file directly onto it.

## Building from Source

### Prerequisites

- [Rust](https://www.rust-lang.org/tools/install) (Edition 2024)

### Build & Run

```bash
git clone https://github.com/foxdie987/komaz.git
cd komaz

# Build optimized release binary
cargo build --release

# Run directly
cargo run --release

# Or open a specific comic, PDF, or EPUB
cargo run --release -- /path/to/file.cbz
```

## Project Structure

- `src/main.rs` — Application entry point, window icon loading, CLI argument handling, and `eframe` configuration.
- `src/app/` — UI and application state modules:
  - `mod.rs` — `CbzApp` and typed `ActiveDocument` (`ComicViewState` / `EpubViewState`), navigation, worker event handling, prefetching, debounced state saves, GPU upload pacing, and input dispatch.
  - `canvas.rs` — Paged comic/PDF rendering canvas, 1-page/2-page spreads, zoom/pan clamping, click zones, hover arrows, and welcome screen with resume prompt.
  - `vertical_view.rs` — Virtualized continuous Vertical / Webtoon reader with per-page dimension tracking, zero-jump scroll compensation, zoom/resize anchoring, and repurposed click-zone scrolling.
  - `epub_view.rs` — Reflowable EPUB reader, 2-column/1-column layouts, margin-aware click zones, automatic 1-page illustration spreads, position anchoring, and auto-scrolling Chapters TOC sidebar.
  - `hud.rs` — Adaptive top toolbar, floating `Show HUD` button, and docked/hover bottom page & chapter slider.
  - `dialogs.rs` — Scrollable Settings and About windows.
  - `fonts.rs` — Cross-platform OS font loader (UI sans, dedicated Georgia/serif EPUB family, symbols, and lazy CJK fallback).
- `src/archive/` — Modular multi-format archive backend:
  - `mod.rs` — `ComicArchive`, `RawByteCache`, magic-byte format detection, natural sorting, and ordinal mapping.
  - `zip.rs`, `sevenz.rs`, `rar.rs` — Parallel ZIP/non-solid 7z readers, small solid 7z RAM cache, and large solid 7z/RAR streaming.
  - `stream.rs` — Persistent solid-archive streamer state machine with forward lookahead, rewind, and recoverable errors.
  - `comic_info.rs` — `ComicInfo.xml` metadata parser.
- `src/epub/` — Modular EPUB 2/3 parser with persistent ZIP indexing:
  - `mod.rs` — `EpubBook`, public block/chapter types, `is_epub`, section label helpers, and shared ZIP/XML/path utilities.
  - `package.rs` — OPF metadata/manifest/spine parser and EPUB 3 `nav` / EPUB 2 `toc.ncx` TOC parsers.
  - `chapters.rs` — Mid-chapter split merging, front/back matter filtering, and sequential chapter numbering.
  - `xhtml.rs` — XHTML-to-block parser (headings, styled spans, blockquotes, images, rules, `<ruby>` handling).
- `src/decode.rs` — Image decoding with explicit `image::Limits` and SIMD Lanczos3 height/width downscaling (`fast_image_resize`).
- `src/cache.rs` — Bounded display-resolution VRAM `PageCache` supporting single and vertically tiled textures, distance-based eviction, and cross-mode re-decode thresholds.
- `src/pdf.rs` — Pure-Rust PDF rendering backend powered by `hayro` with a pooled warm `RenderCache` worker backend.
- `src/loader.rs` — Dedicated archive opener thread and multi-threaded decode/tiling worker pool with generation tracking and stale-job cancellation.
- `src/hotkeys.rs` — Centralized keybind definitions, modifier filtering, RTL-aware input polling, and formatted shortcut labels for the HUD and About dialog.
- `src/state.rs` — Atomic, per-field resilient portable persistence for user settings and resume history (`config/komaz_state.json`) via `serde` and `serde_json`.

## License

Licensed under the [Apache License 2.0](LICENSE).

RAR/CBR decompression relies on the UnRAR library, which is distributed under its own restricted license (decompression only; the RAR compression algorithm may not be reimplemented). See [`unrar`](https://crates.io/crates/unrar) for details.

---

[![Latest Release](https://img.shields.io/github/v/release/foxdie987/komaz)](https://github.com/foxdie987/komaz/releases/latest)
[![License](https://img.shields.io/github/license/foxdie987/komaz)](https://github.com/foxdie987/komaz?tab=Apache-2.0-1-ov-file)