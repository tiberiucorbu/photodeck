# AGENT.md — PhotoDeck Engineering Guide

This document describes the architecture, crate boundaries, protocol, conventions, and roadmap of **PhotoDeck** so any developer or coding agent can work cleanly in this repository.

---

## 1. Architecture & Three Target Modes

PhotoDeck shares one pure-Rust core (`photodeck-core`) across **three first-class deployment modes**:

1. **Full Web (`photodeck-wasm` + FSA / Drag-Drop)** — *"open, check/edit, close, no drama"*. Pure static site (GitHub Pages / personal site), zero install, 100% client-side private. Best for quick photo inspection, editing, and small-to-medium folders (acknowledging browser FSA's slow recursive scan & desktop-Chromium-only write limits).
2. **Desktop App (`photodeck-headless` single binary + Browser Tab or Native Shell)** — One self-contained ~5 MB executable with the UI embedded inside (`include_str!`), instant native parallel scanning, live OS folder watching, and `.photodeck.ini` non-destructive sidecars.
3. **Headless Media Server / Potato (`photodeck-headless --bind 0.0.0.0 --max-ram-bases 4 --preview-px 1280`)** — Runs on Raspberry Pi, low-RAM Linux boxes, or a home NAS with zero external shared libraries (`libc`/`libm` only) and is browsed from any laptop, tablet, or phone on the LAN.

```text
               ┌───────────────────────────────────────────┐
               │       photodeck-core  (pure Rust)         │
               │  • Non-destructive edit pipeline (RGBA)   │
               │  • Per-folder .photodeck.ini sidecar I/O  │
               │  • EXIF reader & RGB histogram            │
               │  • SIMD Lanczos-3 / Bilinear scaling      │
               └──────────────┬───────────────┬────────────┘
                              │               │
          (Modes 2 & 3: bin)  │               │ (Mode 1: static web)
                              ▼               ▼
          ┌──────────────────────────┐   ┌─────────────────────────┐
          │   photodeck-headless     │   │    photodeck-wasm       │
          │ • Single binary w/ UI    │   │ • WasmPhoto LRU handle  │
          │ • Parallel scan (jwalk)  │   │ • Thumb / EXIF / INI    │
          │ • Live watcher (notify)  │   │ • FSA / drag-drop web   │
          │ • Tunable RAM LRU + disk │   └─────────────────────────┘
          │ • HTTP POST RPC + SSE    │
          └────────────┬─────────────┘
                       │ JSON-RPC commands/events + HTTP JPEGs
           ┌───────────┴───────────┐
           ▼                       ▼
  ┌─────────────────┐     ┌──────────────────┐
  │ Browser Tab UI  │     │ Native Desktop UI│
  │    ui/web/      │     │  (future shell)  │
  └─────────────────┘     └──────────────────┘
```

---

## 2. Workspace Layout & Crate Boundaries

```text
Cargo.toml                       # Workspace root
crates/
├── photodeck-proto/             # Shared RPC wire types & domain models (serde only)
│   └── src/lib.rs               # RpcRequest, RpcResponse, RpcEvent, EditOp, PhotoSummary, ExifMetadata, Histogram
├── photodeck-core/              # PURE Rust image & sidecar engine — MUST remain OS/FS-free (wasm32-ready)
│   └── src/
│       ├── lib.rs               # MediaKind classification (Photo/RAW/Video), ignored dirs, edit hashing
│       ├── exif.rs              # EXIF reader from raw bytes (kamadak-exif)
│       ├── raw.rs               # Optional `raw` feature: camera RAW decode (rawler) with fast preview extract
│       ├── pipeline.rs          # EXIF orientation, SIMD resize, EditOp pipeline, watermark, multi-format export, histogram
│       └── sidecar.rs           # Lossless .photodeck.ini parser/serializer & compact crop64 / vtrim encoder
├── photodeck-headless/          # Native single-file daemon binary (embeds ui/web/)
│   └── src/
│       ├── main.rs              # CLI (clap), Axum HTTP/SSE server, token/CORS auth, Range video, embedded UI
│       ├── db.rs                # Bundled SQLite (WAL) persistent metadata & content-hash index
│       ├── library.rs           # In-memory index, jwalk scanner, batch edit, 2-stage BLAKE3 duplicate finder
│       ├── cache.rs             # Disk thumb cache, RAM decoded-base LRU, prewarm worker, parallel export & safe baked save
│       ├── video.rs             # Optional ffmpeg video thumbnailing & frame snapshot (clean fallback if absent)
│       ├── rpc.rs               # JSON-RPC dispatcher for POST /api/rpc
│       └── watcher.rs           # Debounced OS folder watcher (notify) pushing Library.changed events
├── photodeck-desktop/           # Native GPU desktop app (eframe/egui, zero WebView; hybrid local engine + remote SSE client)
│   └── src/
│       ├── main.rs              # CLI (--connect, --token, local roots), procedural icon, eframe launcher
│       ├── backend.rs           # Hybrid DesktopBackend: in-process local engine + remote HTTP/SSE client (ureq)
│       ├── textures.rs          # Top-to-bottom GPU thumbnail LRU + priority latest-wins editor preview loader
│       └── app.rs               # Dark-studio egui UI (virtualized grid, Photo Tray, dupes, 1-up editor, crop, histogram, export)
└── photodeck-wasm/              # wasm-bindgen bindings over photodeck-core for Mode 1 (Full Web)
    └── src/lib.rs               # WasmPhoto, render_thumb_jpeg, read_exif_json, sidecar helpers
ui/
└── web/                         # No-build Lit 2.8 ES modules (.mjs + import map), embedded in daemon & deployable statically
    ├── index.html               # Import map + <tc-photodeck>
    ├── photodeck.mjs            # Modern dark-studio LitElement UI (<tc-photodeck>) with responsive mobile layout & live-scrub
    ├── transport.mjs            # Dual backend: DaemonBackend (HTTP POST + SSE) + WebLocalBackend (streaming FSA / drag-drop)
    ├── web-cache.mjs            # IndexedDB handle/thumbnail cache + optional second FSA cache folder
    ├── web-engine.mjs           # Worker-pooled WASM SIMD / OffscreenCanvas 2D photo & histogram pipeline
    ├── render-worker.mjs        # Off-main-thread ES module Web Worker for decode, filters & histograms
    └── vendor/                  # Minimal Lit 2.8 ESM runtime (32 KB) for offline single-binary mode
scripts/
└── build-wasm.sh                # Local helper to build photodeck-wasm (simd128) into ui/web/pkg/
docs/
└── FULL_WEB_WASM.md             # Step-by-step instructions to compile photodeck-wasm & deploy static Full-Web mode
```

### Hard Invariants (Do Not Break)
1. **`photodeck-core` and `photodeck-proto` MUST NOT depend on `std::fs`, `tokio`, `notify`, or any OS-only crate.** Every function takes `&[u8]`, `&str`, or `RgbaImage` so both crates compile cleanly to `wasm32-unknown-unknown`.
2. **Use ID handles (`PhotoId`, `FolderId`) and `Arc<RgbaImage>`**, never lifetime-coupled reference graphs across structs.
3. **No `unsafe` in application code.** Delegate SIMD hot loops to vetted crates (`fast_image_resize`, `image`/`zune-jpeg`, `blake3`).
4. **Original photo files are never modified in-place.** All edits, stars, and captions are stored non-destructively in per-folder `.photodeck.ini` files via atomic write-temp + rename, preserving any unknown sections/keys.
5. **UI must remain stateless over the API.** `ui/web/` (and any future native UI) communicates strictly via `POST /api/rpc`, `GET /api/events` (SSE), and `/api/*` media routes.
6. **Per-file fault isolation & mass-failure detection.** A corrupted, truncated, or unreadable file MUST NEVER break a folder scan, thumbnail grid, pre-warmer, duplicate scan, or batch export:
   - Decoders are wrapped in `std::panic::catch_unwind`; unreadable thumbnails return a clean `"CANNOT READ"` placeholder without aborting anything.
   - Isolated bad files are quietly ignored (`"Cannot read"`).
   - Systemic failures (`>= 5` failed AND `>= 25%` of attempted files, OR `>= 15` failed) flip `HealthReport.possible_bug = true` and emit `Library.health` so the UI surfaces a clear diagnostic error banner (indicating a likely bug, unsupported format, or broken storage).

---

## 3. Headless RPC Protocol & HTTP Endpoints

### Transport & Security Architecture Decision (HTTP POST + SSE, No WebSockets)
- **Why SSE instead of WebSocket**:
  - Client → server traffic is pure request/response (`POST /api/rpc`); server → client traffic is low-frequency state notifications (`Library.changed`, `Photo.updated`, `Library.health`).
  - Plain HTTP + SSE works cleanly through **Caddy, Nginx, Traefik, Cloudflare Tunnel, Tailscale Serve, Authelia/Authentik, and HTTP Basic Auth** without fragile `Upgrade` headers or custom WS framing.
  - Behind HTTPS/HTTP2, SSE + RPC + thumbnails multiplex over a single TLS connection with zero 6-socket HTTP/1.1 contention.
  - Standard browser CORS preflight on `POST application/json` protects localhost from cross-site hijacking (unlike browser WebSocket upgrades), and dropping `tungstenite`/`tokio-tungstenite` shrinks dependencies and attack surface.
- **Endpoints & Headers**:
  - `POST /api/rpc` — JSON-RPC commands over standard HTTP.
  - `GET /api/events` — **Server-Sent Events (`EventSource`)** sending `X-Accel-Buffering: no`, `Cache-Control: no-cache, no-transform`, and 20s `: keep-alive` heartbeats so reverse proxies never buffer or drop idle streams.
  - `POST /api/auth` — Exchanges `--token` for an `HttpOnly; SameSite=Strict` session cookie so `<img>`, `<video>`, and `EventSource` authenticate cleanly without **ever** placing secrets in URL query strings or proxy access logs.
- **Hardened Defaults**:
  - Default bind is `127.0.0.1` with strict **same-origin only** CORS (add `--allow-origin <ORIGIN>` only when explicitly connecting a cross-origin UI).
  - Optional `--token <SECRET>` (or `PHOTODECK_TOKEN`) guards all `/api/*` endpoints via `Authorization: Bearer`, `X-PhotoDeck-Token`, or the `HttpOnly` session cookie, while keeping `/` accessible for the login prompt.
  - Recommended LAN/remote deployment: keep `photodeck-headless` bound to `127.0.0.1:4390` behind an HTTPS reverse proxy (Caddy, Nginx, or Tailscale Serve) for TLS 1.3 + HTTP/2 + proxy-level auth.

### Implemented RPC Methods (Milestones 1 & 2)

| Method | Params | Returns | Side Effects / Events |
|---|---|---|---|
| `Library.getStatus` | `{}` | `ScanProgress` | — |
| `Library.getHealth` | `{}` | `HealthReport` | Reports isolated unreadable count vs systemic `possible_bug` alert |
| `Library.addRoot` | `{ path }` | `ScanProgress` | Canonicalizes dir, starts watcher, rescans, prewarms, emits `Library.changed` |
| `Library.removeRoot` | `{ path }` | `ScanProgress` | Removes root, rescans, emits `Library.changed` |
| `Library.scan` | `{}` | `ScanProgress` | Rescans all roots, prewarms, emits `Library.changed` |
| `Library.listFolders` | `{}` | `FolderInfo[]` | Sorted by `latest_mtime` descending |
| `Library.listPhotos` | `{ folder_id?, query?, starred_only?, edited_only?, videos_only?, raw_only? }` | `PhotoSummary[]` | Filters by folder, search, star, edited, video, RAW |
| `Library.findDuplicates` | `{}` | `DuplicateGroup[]` | 2-stage size-bucket + parallel BLAKE3 hash (cached in SQLite) |
| `Metadata.getDetails` | `{ photo_id }` | `PhotoDetails` | Reads EXIF + dimensions lazily (persisted to SQLite) |
| `Metadata.setStar` | `{ photo_id, starred }` | `PhotoSummary` | Updates `.photodeck.ini`, emits `Photo.updated` |
| `Metadata.setCaption` | `{ photo_id, caption }` | `PhotoSummary` | Updates `.photodeck.ini`, emits `Photo.updated` |
| `Edit.getStack` | `{ photo_id }` | `EditStack` | Returns current non-destructive ops |
| `Edit.setStack` | `{ photo_id, ops }` | `PhotoSummary` | Persists ops to `.photodeck.ini`, emits `Photo.updated` |
| `Edit.batchApply` | `{ photo_ids, ops, replace? }` | `PhotoSummary[]` | Merges/replaces ops across selection, emits `Photo.updated` |
| `Edit.revert` | `{ photo_id }` | `PhotoSummary` | Clears ops in `.photodeck.ini` (keeps star/caption), emits `Photo.updated` |
| `Export.toFolder` | `{ photo_ids, dest_dir, max_dim?, format, quality, rename_sequential, watermark? }` | `ExportResult` | Parallel rayon export to JPEG/PNG/WebP with optional resize & watermark |
| `Export.saveBaked` | `{ photo_id, quality? }` | `PhotoSummary` | Backs up untouched original into `.photodeck-originals/`, writes baked file |
| `Export.restoreOriginal` | `{ photo_id }` | `PhotoSummary` | Restores original from `.photodeck-originals/`, clears edits |
| `Video.snapshot` | `{ photo_id, time_sec }` | `{ saved_path }` | Captures full-res video frame via `ffmpeg` and rescans |

### HTTP Media Endpoints
- `GET /api/thumb/{id}?w=360` — Disk-cached edited thumbnail JPEG (`quality=80`, immutable ETag; supports Photos, RAW, and Videos).
- `GET /api/preview/{id}?w=1600` — Edited preview JPEG (`quality=88`), served from the RAM decoded-base LRU.
- `GET /api/original/{id}?w=1600` — Unedited original preview JPEG for Before/After and A/A comparison.
- `GET /api/media/{id}` — Original media file streaming with full HTTP Range (`206 Partial Content`) support for `<video>` scrubbing.
- `GET /api/histogram/{id}` — JSON 256-bin `{ r, g, b, luma }` histogram computed from the RAM base LRU.

---

## 4. Non-Destructive Edit Operations (`EditOp`)

Currently implemented in `photodeck-core/src/pipeline.rs` and serialized in `sidecar.rs`:
- `Rotate { turns: 1..3 }` (`rotate=rotate(N)`)
- `Crop { left, top, right, bottom }` (`crop64=1,<16-hex>`)
- `Straighten { angle_deg }` (`tilt=1,<norm>,0`) — bilinear rotation + largest inscribed aspect-preserving crop
- `FeelingLucky` (`enhance=1`) — auto color + auto contrast + subtle saturation lift
- `AutoContrast` (`autolight=1`) — 0.5%–99.5% luma percentile stretch
- `AutoColor` (`autocolor=1`) — per-channel balanced stretch
- `Tuning { fill_light, highlights, shadows, color_temp }` (`finetune2=1,...`)
- `Bw` (`bw=1`), `Sepia` (`sepia=1`), `Warmify` (`warm=1`), `Invert` (`invert=1`)
- `Saturation { amount }` (`sat=1,...`), `Sharpen { amount }` (`unsharp2=1,...`), `Vignette { strength, radius }` (`vignette=1,...`)

---

## 5. Performance Notes

Always benchmark and run interactive sessions in **`--release`** mode (debug builds are ~30–50× slower on JPEG decode and pixel loops).

Measured in `--release` on a real 1,017-photo library (largest file 3.34 MB PNG):
- Initial parallel scan: **12 ms**
- Cached thumbnail: **1.0 ms** (cold decode: ~100 ms)
- Interactive edit preview (warm RAM base LRU): **~35 ms**
- Live RGB histogram (warm RAM base LRU): **~3 ms**

---

## 6. Build, Test & Run

```bash
# Run all unit tests
cargo test --workspace

# Build optimized release binary
cargo build --release --bin photodeck-headless

# Start headless daemon + embedded browser-tab UI on http://127.0.0.1:4390
./target/release/photodeck-headless --port 4390 ~/Pictures

# Potato / Raspberry Pi / LAN media server preset (<64 MB RAM)
./target/release/photodeck-headless --bind 0.0.0.0 --port 4390 --max-ram-bases 3 --preview-px 1280 /mnt/photos

# Build WASM bundle for Mode 1 — see docs/FULL_WEB_WASM.md for full instructions:
#   RUSTFLAGS="-C target-feature=+simd128" cargo build --release --target wasm32-unknown-unknown -p photodeck-wasm
#   wasm-bindgen --target web --no-typescript --out-dir ui/web/pkg target/wasm32-unknown-unknown/release/photodeck_wasm.wasm
```

CLI options:
- `--bind <IP>` (default `127.0.0.1`; keep on localhost behind an HTTPS reverse proxy)
- `--port <PORT>` (default `4390`)
- `--cache-dir <DIR>` (default `$XDG_CACHE_HOME/photodeck/thumbs`)
- `--db-path <FILE>` (default `$XDG_CACHE_HOME/photodeck/index.db`)
- `--ui-dir <DIR>` (optional dev override; defaults to embedded single-binary UI)
- `--max-ram-bases <N>` (default `12`; use `2–4` on low-RAM devices)
- `--preview-px <PX>` (default `1600`; use `1280` on low-RAM devices)
- `--no-prewarm` (disable background thumbnail pre-warming)
- `--token <SECRET>` / `PHOTODECK_TOKEN` (optional Bearer/HttpOnly-cookie auth for all `/api/*` routes)
- `--allow-origin <URL>` (repeatable CORS allowlist; strict same-origin if omitted)

### HTTPS Reverse Proxy Examples

**Caddy** (automatic TLS + HTTP/2 + zero-config SSE):
```caddyfile
photos.home.arpa {
    reverse_proxy 127.0.0.1:4390
}
```

**Nginx**:
```nginx
location / {
    proxy_pass http://127.0.0.1:4390;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_buffering off; # SSE X-Accel-Buffering: no is also sent by photodeck-headless
}
```

**Tailscale Serve** (zero-config private HTTPS over WireGuard):
```bash
tailscale serve --bg http://127.0.0.1:4390
```

---

## 7. Roadmap & Next Iterations

See [MILESTONES.md](MILESTONES.md) for the full milestone breakdown (Milestone 2: virtualized 100k grid, SQLite, RAW/HEIC/Video, A/B compare, export; Milestone 3: Full-Web WASM + FSA mode; Milestone 4: Retouch, albums, collages, cross-platform releases; Milestone 5: optional local-only AI).
