# PhotoDeck

A fast, local-first, **headless photo library & non-destructive editing engine** written in Rust, with an HTTP JSON-RPC + Server-Sent Events (SSE) API and a no-build Lit 2.8 browser-tab UI.

## Highlights
- **Blazing-fast native scanning & watching**: Scans 1,000+ photos in ~12 ms using parallel directory traversal (`jwalk`) and live OS file watching (`notify`) — avoiding slow browser File System Access (FSA) recursive scans.
- **Headless core, pluggable UI (proxy-friendly HTTP + SSE)**: One Rust daemon exposes standard `POST /api/rpc`, `GET /api/events` (SSE), and cached JPEG/video endpoints — works seamlessly behind Caddy, Nginx, or Tailscale HTTPS proxies with optional `--token` / `HttpOnly` cookie auth.
- **Non-destructive editing**: Rotate, Crop (with aspect ratios), Straighten, Auto Contrast/Color, Feeling Lucky, Fill Light / Highlights / Shadows / Color Temperature, B&W, Sepia, Warmify, Saturation, Sharpen, Vignette, Invert, Undo/Redo/Revert, and Before/After compare (`Space`). All edits, stars, and captions are stored in per-folder `.photodeck.ini` sidecars — original image files are never altered.
- **Instant interactive previews**: In-memory 1600px decoded-base LRU cache + SIMD Lanczos-3/Bilinear resizing (`fast_image_resize`) + disk thumbnail cache (~1 ms cached thumbs, ~35 ms edit updates, ~3 ms live RGB histograms).
- **WASM-ready core**: `photodeck-core` and `photodeck-proto` contain zero OS/filesystem dependencies.

## Three Deployment Modes (One Core)

1. **Full Web (`photodeck-wasm` + FSA / Drag-Drop)** — Open in a browser tab, view/edit photos, close tab — zero install, 100% client-side private.
2. **Native Desktop (`photodeck-desktop`)** — Pure Rust GPU desktop app (`eframe`/`egui`, zero WebView/Electron/browser runtime) with direct in-process `jwalk` scanning, native OS folder pickers, GPU-accelerated virtualized grid, and optional remote connection to any `photodeck-headless` server.
3. **Headless Media Server / Potato (`photodeck-headless`)** — One stripped self-contained binary with embedded browser-tab UI (`--open` to auto-open browser, or `--bind 127.0.0.1` behind Caddy/Nginx/Tailscale HTTPS proxy) running on a Raspberry Pi, NAS, or old laptop.

## Quick Start

```bash
# 1. Native GPU Desktop App (zero browser/WebView)
cargo build --release -p photodeck-desktop
./target/release/photodeck-desktop ~/Pictures

# Or connect the native desktop app to a remote PhotoDeck headless server
./target/release/photodeck-desktop --connect https://photos.example.com --token "$PHOTODECK_TOKEN"

# Linux desktop launcher & user install (~/.local/bin + menu entry)
./packaging/linux/install-user.sh

# 2. Single self-contained Headless Server (embedded Lit browser-tab UI)
cargo build --release -p photodeck-headless
./target/release/photodeck-headless --port 4390 --open ~/Pictures

# Low-RAM / Raspberry Pi / LAN media server
./target/release/photodeck-headless --bind 127.0.0.1 --port 4390 --max-ram-bases 3 --preview-px 1280 /mnt/photos
```

## Architecture & Roadmap

- [AGENT.md](AGENT.md) — Architecture, crate boundaries, JSON-RPC/HTTP API, performance model, and build instructions.
- [docs/FULL_WEB_WASM.md](docs/FULL_WEB_WASM.md) — Step-by-step guide to compiling `photodeck-wasm` and running 100% static Full-Web mode.
- [MILESTONES.md](MILESTONES.md) — Completed work and planned next iterations across Web, Desktop, and Potato Server modes.

## License

Licensed under the **[PolyForm Noncommercial License 1.0.0](LICENSE)** — free for personal, educational, research, and non-commercial use.
