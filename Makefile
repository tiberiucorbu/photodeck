.PHONY: dev-install install run test wasm check

# Fast incremental debug build + reinstall to ~/.local/bin (~2-5s after first build)
dev-install:
	./packaging/linux/install-user.sh --dev --desktop-only

# Fast debug build + reinstall + launch native desktop app
run:
	./packaging/linux/install-user.sh --dev --desktop-only --run

# Optimized release build + reinstall both desktop & headless binaries + launcher
install:
	./packaging/linux/install-user.sh --release

# Run all Rust tests and JS module syntax checks
test:
	cargo test --workspace
	node --check ui/web/photodeck.mjs ui/web/transport.mjs ui/web/web-engine.mjs ui/web/web-cache.mjs ui/web/render-worker.mjs

# Build WASM bundle (requires wasm32-unknown-unknown target + wasm-bindgen-cli)
wasm:
	./scripts/build-wasm.sh
