# PhotoDeck — Milestones & Iteration Roadmap

PhotoDeck is built around one pure-Rust core (`photodeck-core`) serving **three target modes**:
1. **Full Web (`photodeck-wasm` + FSA / Drag-Drop)** — open in browser, check/edit photos, close tab, zero install.
2. **Desktop App (`photodeck-headless`)** — single self-contained binary with embedded UI (or thin native shell) for fast local photo libraries.
3. **Headless Media Server / Potato (`photodeck-headless`)** — low-RAM stripped binary running on a Raspberry Pi, NAS, or old Linux box, browsed from any device on the LAN.

---

## Milestone 1 — Core Engine, Headless Daemon & Thin Web UI *(Done)*
- Pure-Rust, OS/FS-free `photodeck-core` (EXIF orientation & metadata, SIMD Lanczos-3/Bilinear resize, 14 non-destructive `EditOp`s, RGB+Luma histogram, lossless `.photodeck.ini` sidecar parser/serializer).
- `photodeck-proto` JSON-RPC request/response/event protocol.
- Single-file `photodeck-headless` binary with embedded `ui/web/`, parallel `jwalk` scanner (~7–12 ms for 1k+ photos), live `notify` watcher, disk thumbnail cache (~1 ms hit), configurable RAM base-preview LRU (~35 ms live edits), and potato CLI flags (`--max-ram-bases`, `--preview-px`, `--bind`).
- Zero-build browser-tab UI (`ui/web/`): watched folders, instant search, starred/edited filters, zoomable grid, 1-up viewer, Before/After compare (`Space`), 1:1 zoom, drag-to-crop overlay, Tuning/Effects tabs, Undo/Redo/Revert, live RGB histogram & EXIF inspector.
- `photodeck-wasm` Rust crate (`wasm-bindgen` exports over `photodeck-core`).

---

## Milestone 2 — Scale, Culling & Modern Media *(Done)*
Focus: make daily management of 10k–100k+ photo libraries effortless on both Desktop and Potato servers.

- **Virtualized Grid in `ui/web/`** *(Done)*: Windowed DOM rendering so 50k–100k photo folders scroll at 60fps with minimal browser memory.
- **Persistent SQLite Index (`photodeck-headless`)** *(Done)*: Bundled SQLite WAL database caching dimensions, EXIF dates, and BLAKE3 content hashes across restarts.
- **Background Thumbnail Pre-Warming** *(Done)*: Low-priority background worker pre-generating missing disk thumbnails on startup (opt-out via `--no-prewarm`).
- **Modern Formats** *(Done; HEIC/AVIF deferred)*:
  - Camera **RAW** decoding (`rawler` — CR2/CR3/NEF/ARW/ORF/RAF/DNG with fast embedded preview extraction + full demosaic fallback).
  - **Video support**: `ffmpeg` thumbnailing (with graceful placeholder fallback), HTTP Range `<video>` playback (`/api/media/{id}`), non-destructive trim (`vtrim`), and **Take Snapshot**.
  - *Next up*: HEIC / AVIF decoding.
- **Culling & Comparison** *(Done)*:
  - **A/A & A/B Side-by-Side Compare** (Original vs Edited, or any two photos side-by-side).
  - **Photo Tray (Hold Selection)**: Pin photos across folders (`Ctrl+H`) for batching, A/B compare, and export.
  - **Batch Edit & Copy/Paste All Effects** (`Edit.batchApply`).
  - **Duplicate Finder** (`Library.findDuplicates` — 2-stage size-collision + parallel BLAKE3 hash).
- **Export & Safe Save** *(Done)*:
  - **Export to Folder** (`Export.toFolder` — parallel `rayon` export to JPEG/PNG/WebP, optional resize, quality, sequential numbering, and text watermark).
  - **Safe Baked Save & Restore** (`Export.saveBaked` / `Export.restoreOriginal` with automatic `.photodeck-originals/` backup).

---

## Milestone 3 — Full Web Mode ("Open, Check, Close, No Drama") *(Done)*
Focus: zero-install static site hosted on GitHub Pages / personal website using `photodeck-wasm` (with automatic zero-dependency OffscreenCanvas fallback).

- **WASM Build & CI Pipeline** *(Done)*: `scripts/build-wasm.sh` + GitHub Actions `.github/workflows/ci-wasm.yml` compiling `photodeck-wasm` to `wasm32-unknown-unknown` with `simd128` + `wasm-bindgen --target web` into `ui/web/pkg/`.
- **Web Worker Pool** *(Done)*: `ui/web/render-worker.mjs` + worker pool in `ui/web/web-engine.mjs` running image decode, filter pipeline (WASM SIMD or `OffscreenCanvas` 2D), thumbnailing, and histograms off the main thread with automatic main-thread fallback.
- **Dual Transport Adapter & Progressive FSA** *(Done)*:
  - Auto-detect live `photodeck-headless` daemon (`POST /api/rpc` + SSE `/api/events`) vs standalone static hosting.
  - In static mode: **Drag & Drop**, **`<input type="file" multiple>`**, and **File System Access API (`showDirectoryPicker`)** with streaming breadth-first batches (24 files/batch + 120 ms heartbeat), pause-while-viewing, top-to-bottom viewport-first thumbnail queue, cancel/stop, and `.photodeck.ini` write-back.
  - **Persistent Client-Side Cache (`ui/web/web-cache.mjs`)**: IndexedDB persistence for saved FSA library handles (1-click reopen), built-in LRU IndexedDB thumbnail cache, and optional **second FSA Cache Folder** for quota-free disk thumbnail caching.
  - **Client-Side Download/Export**: Download edited photo(s) directly from browser memory.
- **Live-Scrub Slider Accelerator** *(Done)*: Instant 60fps CSS/transform live preview while dragging any tone/straighten/saturation/sharpen/vignette slider with zero server or sidecar churn, committing the authoritative `EditOp` on pointer-up.
- **Mobile & Touch UX** *(Done)*: Responsive 2-row non-overlapping portrait header, History API `popstate` support so Android Back returns from photo to Library without aborting scans, swipe left/right navigation, and collapsible full-height mobile Adjustment sheet.

---

## Milestone 4 — Editing Depth, Organization & Packaging
Focus: timeless everyday features without legacy bloat.

- **Editing Tools** *(Done)*:
  - **Retouch (Healing / Clone Brush)** with interactive canvas brush & per-stroke undo/redo stored in `.photodeck.ini` (`retouch=1,...`).
  - **Red Eye** click-to-fix correction preserving specular catchlights (`redeye=1,...`).
  - **Local Contrast / Clarity**, **Filtered B&W** (Red/Orange/Yellow/Green/Blue), **Graduated Tint**, and **Soft Focus / Focal B&W** (with click-to-place focal center).
  - **Non-destructive Text Overlay** (`text=1,...`) with customizable position, size, and color.
- **Organization**:
  - **Virtual Albums**, **Tags & Quick Tags**, **Timeline View**, **Fullscreen Slideshow**, and **Adjust Photo Date/Time**.
  - **Grid / Mosaic Collage Maker**.
  - **Places Map** (offline/OSM Leaflet or MapLibre pins from local GPS EXIF — zero cloud tracking).
- **Desktop & Cross-Platform Distribution** *(Done)*:
  - **Native Rust GPU Desktop App (`crates/photodeck-desktop`, `eframe`/`egui`)**: Zero WebView / zero Electron hybrid desktop app — runs local `jwalk`/SQLite/`photodeck-core` engine directly in-process (direct RGBA → GPU texture upload, zero HTTP hop) OR connects to any remote `photodeck-headless` server over HTTP POST + SSE with Bearer token auth.
  - **Single-binary GitHub Releases** (`.github/workflows/release.yml`): Cross-platform CI building stripped `photodeck-desktop` + `photodeck-headless` archives for Linux (`x86_64`), macOS (Apple Silicon + Intel), and Windows (`x86_64`).
  - **Linux Desktop Integration**: `packaging/linux/photodeck.desktop`, SVG icon, and `packaging/linux/install-user.sh` user installer.
  - **`--open` CLI flag** on `photodeck-headless` to launch the default browser tab automatically.
  - *Next up*: Android Termux / WebView APK packaging & pinch-to-zoom.

---

## Milestone 5 — Optional Local-Only AI (Strictly Offline)
- **Local Face Detection & People Albums**: Modern lightweight ONNX detection + embeddings (e.g., SCRFD + ArcFace via `ort` / `tract`), strictly opt-in, 100% local, with portable XMP `mwg-rs` region write-back.
- **Local Semantic Search**: Optional offline CLIP/SigLIP image embeddings for natural-language search across private archives.
