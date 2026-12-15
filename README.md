# Komaz

A fast, lightweight, native comic and manga reader for `CBZ`, `CBR`, `CB7`, `ZIP`, and `RAR` archives, built with Rust and [`egui`](https://github.com/emilk/egui).

Komaz is designed for distraction-free reading with asynchronous page decoding, a sliding-window texture cache for smooth page turns, and full support for double-page spreads and right-to-left (RTL) manga layouts.

## Scope

Komaz is built around a simple goal: **open a comic archive, render it fast, and stay out of your way.**

- **Lightweight & Native**: Built with Rust and `egui` for a small footprint, instant startup, and smooth page turns—no Electron or web runtime overhead.
- **Portable & Clean**: Runs as a single executable with in-memory decompression and portable settings stored beside the binary. No installer, no temp-folder extraction, and no leftover AppData clutter.
- **Reader First**: Your file manager already organizes your folders. Komaz focuses purely on the reading experience.

To keep the app fast, lean, and maintainable, the following are **intentional non-goals**:

- Built-in library managers, databases, or bookshelves
- Online readers, source scrapers, or downloaders
- Accounts, cloud sync, or telemetry
- Archive editors, metadata writers, or plugin systems

## Features

- **Wide Archive & Image Support**: Opens `.cbz`, `.cbr`, `.cb7`, `.7z`, `.zip`, and `.rar` archives containing `JPG`, `JPEG`, `PNG`, `WebP`, `GIF`, or `BMP` images. Automatically ignores `__MACOSX/` entries and sorts pages using natural ordering (`natord`).
- **Reading Modes**:
  - **Single & Double-Page Spreads**: Switch seamlessly between 1-page and 2-page views.
  - **LTR & RTL Support**: Flip reading direction for Western comics (Left-to-Right) or manga (Right-to-Left), updating both page layout and navigation controls.
- **Smooth, Non-Blocking Performance**: A dedicated background worker thread decompresses and decodes images off the UI thread while a sliding-window VRAM cache pre-fetches adjacent pages.
- **Distraction-Free UI**: Toggleable HUD with a hover-to-reveal button at the top of the screen, fullscreen mode, and hover-only edge navigation arrows.
- **Flexible Opening**: Open files via the native file dialog, drag-and-drop directly onto the window, pass a file path from the CLI, or associate `.cbz` files with the executable ("Open with").
- **Zoom & Pan**: Smoothly zoom in/out and drag to pan around high-resolution pages.

## Controls & Shortcuts

| Action | Shortcut / Input |
| :--- | :--- |
| **Open File** | `Ctrl + O` or Drag & Drop onto window |
| **Next Page** | `Space`, `Right Arrow` (LTR), or `Left Arrow` (RTL) |
| **Previous Page** | `Backspace`, `Left Arrow` (LTR), or `Right Arrow` (RTL) |
| **First / Last Page** | `Home` / `End` |
| **Toggle 1-Page / 2-Page Spread** | `D` |
| **Toggle LTR / RTL Direction** | `M` |
| **Toggle Fullscreen** | `F` or `F11` |
| **Toggle HUD** | `H` |
| **Zoom In / Out** | `Ctrl + Mouse Wheel` |
| **Pan** | Click and Drag |
| **Exit Fullscreen / Reset View** | `Esc` *(exits fullscreen first; otherwise resets zoom & pan)* |

## Download

Download the latest Windows binary from the [GitHub Releases](https://github.com/foxdie987/komaz/releases/latest) page:

1. Download the `.zip` archive under **Assets**.
2. Extract `komaz.exe` to any folder.
3. Run `komaz.exe`.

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

# Or open a specific comic archive
cargo run --release -- /path/to/comic.cbz
```

## Project Structure

- `src/main.rs` — Application entry point, CLI argument handling, and `eframe` window configuration.
- `src/app.rs` — UI state, `egui` rendering (canvas, spreads, HUD, hover arrows), input handling, and VRAM texture caching.
- `src/loader.rs` — Background worker thread and channel-based message passing for non-blocking archive loading and image decoding.
- `src/hotkeys.rs` — Centralized keybind definitions, RTL-aware keyboard input polling, and formatted shortcut labels for the HUD and About dialog.
- `src/archive.rs` — ZIP/CBZ archive reader, natural page sorting, and image decoding.
- `src/state.rs` — manages portable persistence for Komaz's user preferences and reading progress using serde and serde_json.

## License

Licensed under the [Apache License 2.0](LICENSE).

RAR/CBR decompression relies on the UnRAR library, which is distributed under its own restricted license (decompression only; the RAR compression algorithm may not be reimplemented). See [`unrar`](https://crates.io/crates/unrar) for details.

---
[![Latest Release](https://img.shields.io/github/v/release/foxdie987/komaz)](https://github.com/foxdie987/komaz/releases/latest)
[![License](https://img.shields.io/github/license/foxdie987/komaz)](https://github.com/foxdie987/komaz?tab=Apache-2.0-1-ov-file)
