# Full-Web Mode (WASM + FSA / Drag-and-Drop)

PhotoDeck runs **100% client-side in a browser tab** with zero backend server, zero build step, and zero bundler:

- **Works out of the box** using pure ES modules (`photodeck.mjs`, `transport.mjs`, `web-engine.mjs`) + Lit 2.8 + import map + Canvas 2D pixel fallback.
- **Upgrades automatically to Rust WASM (`photodeck-wasm`)** the moment a compiled `./pkg/photodeck_wasm.js` + `photodeck_wasm_bg.wasm` pair is placed alongside `photodeck.mjs`.
- **Also connects to any `photodeck-headless` server** (localhost or LAN potato/NAS) via the **Connect Server** button in the top bar.

---

## 1. Prerequisites (One-Time Setup)

Install the Rust `wasm32-unknown-unknown` target and `wasm-bindgen-cli`:

### Option A — Fedora / Linux system `rustc`
```bash
sudo dnf install rust-std-static-wasm32-unknown-unknown
cargo install wasm-bindgen-cli
```

### Option B — `rustup` (Linux / macOS / Windows)
```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli
```

*(Optional, for smallest `.wasm` size: install `binaryen` for `wasm-opt -Oz`.)*

---

## 2. Build the WASM Bundle

From the repository root:

```bash
# 1. Compile photodeck-wasm with WASM 128-bit SIMD enabled
RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --release --target wasm32-unknown-unknown -p photodeck-wasm

# 2. Generate no-bundler ES module bindings into ui/web/pkg/
wasm-bindgen \
  --target web \
  --no-typescript \
  --out-dir ui/web/pkg \
  target/wasm32-unknown-unknown/release/photodeck_wasm.wasm

# 3. (Optional) Shrink .wasm binary further
wasm-opt -Oz -o ui/web/pkg/photodeck_wasm_bg.wasm ui/web/pkg/photodeck_wasm_bg.wasm
```

Verify the generated files:
```text
ui/web/pkg/
├── photodeck_wasm.js
└── photodeck_wasm_bg.wasm
```

---

## 3. Deploy to Static Hosting (e.g. `tibi.github.io/photodeck/` or GitHub Pages)

Copy the compiled `pkg/` folder right next to `photodeck.mjs`:

```bash
mkdir -p ~/Sync/projects/tibi.github.io/photodeck/pkg
cp ui/web/pkg/photodeck_wasm.js ui/web/pkg/photodeck_wasm_bg.wasm \
   ~/Sync/projects/tibi.github.io/photodeck/pkg/
```

`web-engine.mjs` automatically detects `./pkg/photodeck_wasm.js` on startup:
- If present → uses Rust `photodeck-wasm` (`WasmPhoto`, `render_thumb_jpeg`, `read_exif_json`, `parse_sidecar_json`, `update_sidecar_entry`) with WASM SIMD128.
- If absent → seamlessly falls back to the built-in Canvas 2D `.mjs` pixel engine so the static page always works immediately with zero broken imports.

---

## 4. Browser Capabilities & Known FSA Tradeoffs

| Feature | Chromium Desktop (Chrome/Edge/Brave) | Firefox / Safari Desktop | Mobile (Android / iOS) |
|---|---|---|---|
| **Drag & Drop / Pick Photos** | Full read + edit + download | Full read + edit + download | Full read + edit + download |
| **Open Folder (`showDirectoryPicker`)** | Read/write + `.photodeck.ini` save-back | Falls back to read-only file picker | Falls back to multi-file picker |
| **Large Libraries (10k–100k photos)** | FSA recursive traversal is slow — use `photodeck-headless` instead | Use `photodeck-headless` | Connect to LAN `photodeck-headless` |
| **Live OS Folder Watch** | Not available in browser FSA | Not available | Not available |

**Rule of thumb**: Use **Full-Web mode** for *"open, check/edit photos, close tab — no drama"*; use **`photodeck-headless`** (desktop or LAN potato server) for huge persistent libraries, RAW decoding, and live folder watching.
