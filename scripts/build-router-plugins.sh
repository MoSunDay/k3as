#!/usr/bin/env bash
# Build pinned openrusty vllm-kv-scheduler.wasm into crates/router/assets/ with SHA-256 sidecar (TODO 05-1).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PLUGIN_DIR="$ROOT/link_repos/openrusty/plugins/vllm-kv-scheduler"
OUT_DIR="$ROOT/crates/router/assets"
TARGET="wasm32-unknown-unknown"

mkdir -p "$OUT_DIR"
cargo build --manifest-path "$PLUGIN_DIR/Cargo.toml" --target "$TARGET" --release
SRC="$PLUGIN_DIR/target/$TARGET/release/vllm_kv_scheduler.wasm"
[ -f "$SRC" ] || { echo "missing built wasm: $SRC" >&2; exit 1; }
install -m 0644 "$SRC" "$OUT_DIR/vllm-kv-scheduler.wasm"
(cd "$OUT_DIR" && sha256sum vllm-kv-scheduler.wasm > vllm-kv-scheduler.wasm.sha256 && sha256sum -c vllm-kv-scheduler.wasm.sha256)
ls -lh "$OUT_DIR/vllm-kv-scheduler.wasm"
