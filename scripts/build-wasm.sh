#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-$ROOT_DIR/ui/web/pkg}"

if ! command -v wasm-bindgen >/dev/null 2>&1; then
  echo "error: wasm-bindgen not found. Install with: cargo install wasm-bindgen-cli --locked" >&2
  exit 1
fi

echo "Building photodeck-wasm (wasm32-unknown-unknown + simd128)..."
RUSTFLAGS="-C target-feature=+simd128" \
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" \
    --release --target wasm32-unknown-unknown -p photodeck-wasm

mkdir -p "$OUT_DIR"
wasm-bindgen \
  --target web \
  --no-typescript \
  --out-dir "$OUT_DIR" \
  "$ROOT_DIR/target/wasm32-unknown-unknown/release/photodeck_wasm.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  echo "Optimizing with wasm-opt -O3 --enable-simd..."
  wasm-opt -O3 --enable-simd "$OUT_DIR/photodeck_wasm_bg.wasm" -o "$OUT_DIR/photodeck_wasm_bg.wasm"
fi

echo "WASM bundle ready in $OUT_DIR"
ls -lh "$OUT_DIR"
