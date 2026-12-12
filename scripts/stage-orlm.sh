#!/usr/bin/env bash
# Build and/or atomically stage a verified ORLM binary onto k3as nodes (TODO 04-1).
#
# Usage:
#   # 1. Build ORLM for a specific CUDA architecture (sm_70 | sm_75 | sm_89 | fatbin):
#   scripts/stage-orlm.sh --build --src /path/to/orlm --arch sm_75 --out /tmp/orlm-sm75
#
#   # 2. Atomically stage a local binary + .sha256 sidecar onto local or remote node:
#   scripts/stage-orlm.sh --stage --bin /tmp/orlm-sm75 [--target node04] [--data-dir /root/k3as-d/agent]
#
#   # 3. Stage directly from an already-installed binary on the target node (no rebuild):
#   scripts/stage-orlm.sh --stage-remote-src /opt/orlm/zig-out/bin/orlm --target node03 [--data-dir /root/k3as-d/agent]
set -euo pipefail

MODE=""
SRC=""
ARCH="sm_70"
OUT=""
BIN=""
REMOTE_SRC=""
TARGET=""
DATA_DIR="/root/k3as-d/agent"
ZIG_BIN="${ZIG_BIN:-/usr/local/bin/zig}"
NVCC_BIN="${NVCC_BIN:-/usr/local/cuda/bin/nvcc}"

log() { echo "[stage-orlm] $*"; }
die() { echo "[stage-orlm] ERROR: $*" >&2; exit 1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --build) MODE="build"; shift ;;
    --stage) MODE="stage"; shift ;;
    --stage-remote-src) MODE="stage-remote-src"; REMOTE_SRC="$2"; shift 2 ;;
    --src) SRC="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --bin) BIN="$2"; shift 2 ;;
    --target) TARGET="$2"; shift 2 ;;
    --data-dir) DATA_DIR="$2"; shift 2 ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

case "$MODE" in
  build)
    [[ -n "$SRC" && -d "$SRC" ]] || die "--src must point to an orlm checkout"
    [[ -n "$OUT" ]] || die "--out is required for --build"
    [[ -x "$NVCC_BIN" ]] || die "nvcc not executable at $NVCC_BIN"
    [[ -x "$ZIG_BIN" ]] || die "zig not executable at $ZIG_BIN"
    case "$ARCH" in
      sm_70|sm_75|sm_80|sm_86|sm_89|sm_90|fatbin) ;;
      *) die "unsupported --arch '$ARCH' (expected sm_70|sm_75|sm_80|sm_86|sm_89|sm_90|fatbin)" ;;
    esac
    log "Building CUDA kernels in $SRC/cuda (CUDA_ARCH=$ARCH)"
    make -C "$SRC/cuda" clean
    make -C "$SRC/cuda" NVCC="$NVCC_BIN" CUDA_ARCH="$ARCH" -j"$(nproc)"
    log "Building Zig binary with $ZIG_BIN ($("$ZIG_BIN" version))"
    (cd "$SRC" && "$ZIG_BIN" build -Doptimize=ReleaseFast)
    mkdir -p "$(dirname "$OUT")"
    cp "$SRC/zig-out/bin/orlm" "$OUT"
    chmod 0755 "$OUT"
    SHA="$(sha256sum "$OUT" | awk '{print $1}')"
    printf "%s  orlm\n" "$SHA" > "${OUT}.sha256"
    log "Built $OUT (arch=$ARCH, sha256=$SHA)"
    ;;

  stage)
    [[ -n "$BIN" && -f "$BIN" ]] || die "--bin must point to a built orlm binary"
    LOCAL_SHA="$(sha256sum "$BIN" | awk '{print $1}')"
    DEST_DIR="$DATA_DIR/bin"
    DEST_BIN="$DEST_DIR/orlm"
    DEST_SHA="$DEST_DIR/orlm.sha256"
    TS="$(date +%Y%m%d-%H%M%S)"
    if [[ -z "$TARGET" || "$TARGET" == "local" ]]; then
      mkdir -p "$DEST_DIR"
      if [[ -f "$DEST_BIN" ]]; then
        cp -p "$DEST_BIN" "${DEST_BIN}.bak.${TS}"
      fi
      cp "$BIN" "${DEST_BIN}.tmp"
      chmod 0755 "${DEST_BIN}.tmp"
      mv -f "${DEST_BIN}.tmp" "$DEST_BIN"
      printf "%s  orlm\n" "$LOCAL_SHA" > "$DEST_SHA"
      GOT_SHA="$(sha256sum "$DEST_BIN" | awk '{print $1}')"
      [[ "$GOT_SHA" == "$LOCAL_SHA" ]] || die "local sha mismatch: $GOT_SHA != $LOCAL_SHA"
      log "Staged locally at $DEST_BIN (sha256=$GOT_SHA)"
    else
      ssh "$TARGET" "mkdir -p '$DEST_DIR'"
      scp -q "$BIN" "${TARGET}:${DEST_BIN}.tmp"
      REMOTE_SHA="$(ssh "$TARGET" "
        set -euo pipefail
        if [[ -f '$DEST_BIN' ]]; then cp -p '$DEST_BIN' '${DEST_BIN}.bak.${TS}'; fi
        chmod 0755 '${DEST_BIN}.tmp'
        mv -f '${DEST_BIN}.tmp' '$DEST_BIN'
        sha=\$(sha256sum '$DEST_BIN' | awk '{print \$1}')
        printf '%s  orlm\n' \"\$sha\" > '$DEST_SHA'
        echo \"\$sha\"
      ")"
      [[ "$REMOTE_SHA" == "$LOCAL_SHA" ]] || die "remote sha mismatch on $TARGET: $REMOTE_SHA != $LOCAL_SHA"
      log "Staged on $TARGET:$DEST_BIN (sha256=$REMOTE_SHA)"
    fi
    ;;

  stage-remote-src)
    [[ -n "$TARGET" ]] || die "--target is required with --stage-remote-src"
    [[ -n "$REMOTE_SRC" ]] || die "--stage-remote-src path required"
    DEST_DIR="$DATA_DIR/bin"
    DEST_BIN="$DEST_DIR/orlm"
    DEST_SHA="$DEST_DIR/orlm.sha256"
    TS="$(date +%Y%m%d-%H%M%S)"
    REMOTE_SHA="$(ssh "$TARGET" "
      set -euo pipefail
      [[ -x '$REMOTE_SRC' ]] || { echo 'missing executable $REMOTE_SRC' >&2; exit 1; }
      mkdir -p '$DEST_DIR'
      if [[ -f '$DEST_BIN' ]]; then cp -p '$DEST_BIN' '${DEST_BIN}.bak.${TS}'; fi
      cp '$REMOTE_SRC' '${DEST_BIN}.tmp'
      chmod 0755 '${DEST_BIN}.tmp'
      mv -f '${DEST_BIN}.tmp' '$DEST_BIN'
      sha=\$(sha256sum '$DEST_BIN' | awk '{print \$1}')
      printf '%s  orlm\n' \"\$sha\" > '$DEST_SHA'
      src_sha=\$(sha256sum '$REMOTE_SRC' | awk '{print \$1}')
      [[ \"\$sha\" == \"\$src_sha\" ]] || { echo 'sha mismatch' >&2; exit 1; }
      echo \"\$sha\"
    ")"
    log "Staged on $TARGET:$DEST_BIN from $REMOTE_SRC (sha256=$REMOTE_SHA)"
    ;;

  *)
    die "specify one of --build, --stage, or --stage-remote-src"
    ;;
esac
