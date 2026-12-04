#!/usr/bin/env bash
# T0.2b / Q38 / Q59: release-profile build + SHA256/size registration gate.
#
# CI only ever debug-builds the workspace (fmt/build/test/clippy all run in
# the dev profile), so the release profile (Cargo.toml [profile.release]:
# opt-level 3, thin LTO, codegen-units 1, strip, panic=abort) is compiled by
# no gate until the tag is cut. This script closes that gap the same way the
# v0.2.0 pin-clone release was produced: build with --locked against VERIFIED
# link_repos pins, then register the artifact (commit, describe/tag, workspace
# version, size, SHA256, toolchain) in a JSON manifest that --verify
# re-checks after the tag exists. "Runs clean once on the release tag" is
# the DoD; the FAIL line is honest about every way it can miss.
#
# Modes:
#   default = build release + write the registration manifest (default
#   target/release/init-pro-release.json); verify = recompute SHA256/size of
#   the REGISTERED binary and exit nonzero on mismatch (post-tag self-check;
#   never builds, never writes the manifest); skip-build = register the
#   existing binary without invoking cargo.
#
# link_repos (T0.2b, Q38) - mirror scripts/bootstrap-link-repos.sh verdicts,
# READ-ONLY: a missing pin, a checkout whose HEAD != pinned sha, or a tree
# dirty beyond its patch_marker FAILs the run and points at the bootstrap.
# This script never clones, checks out, or touches a symlinked dev checkout;
# --bootstrap opts in to running the canonical materializer first. The check
# is skipped when no build happens (--skip-build / --verify).
#
# Usage: scripts/release-verify.sh [options]
#   --verify [manifest]   verify-only: recheck the registered binary
#   --skip-build          do not invoke cargo; register the existing binary
#   --bin <path>          binary path override (TEST SEAM: register e.g.
#                         target/debug/init-pro; requires --manifest so the
#                         real registration is never clobbered)
#   --manifest <path>     manifest path (default target/release/init-pro-release.json)
#   --offline             pass --offline to cargo (deps from cache only)
#   --bootstrap           run scripts/bootstrap-link-repos.sh before checking
#   -h|--help             this text
#
# Env: INIT_PRO_OFFLINE / INIT_PRO_VENDOR / INIT_PRO_EMBED pass through to
# crates/init-pro/build.rs untouched and are RECORDED in build.env so an
# embedded-vendor artifact is distinguishable from a default one.
# CARGO_TARGET_DIR relocates the default binary + manifest; INIT_PRO_BIN
# overrides the binary path (same meaning as the e2e scripts; needs --manifest).
# Idempotent; never touches git state (rev-parse/describe/status only).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
LOCK="$ROOT/link_repos.lock"
cd "$ROOT"

log()  { echo "[release-verify] $*"; }
warn() { echo "[release-verify] WARN: $*" >&2; }
err()  { echo "[release-verify]   $*" >&2; }
usage() {
  sed -n 's/^# Usage:/Usage:/p; s/^#   --/--/p' "$0"
  echo "See the header of $0 for the modes and the link_repos contract."
}
# fail <reason>: the one FAIL exit. Every non-PASS termination goes through
# here so the final line is always "release-verify: FAIL (...)" + exit 1.
fail() { echo "release-verify: FAIL ($*)" >&2; exit 1; }
die()  { echo "release-verify: FAIL (usage: $*; try --help)" >&2; exit 2; }

# ---------------------------------------------------------------------------
# Args
# ---------------------------------------------------------------------------
VERIFY=0 SKIP_BUILD=0 OFFLINE=0 BOOTSTRAP=0 BIN_SET=0 MANIFEST_SET=0
BIN="" MANIFEST=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --verify)
      VERIFY=1
      # optional positional manifest (anything not a flag)
      if [[ $# -ge 2 && "$2" != -* ]]; then MANIFEST="$2"; MANIFEST_SET=1; shift; fi ;;
    --skip-build) SKIP_BUILD=1 ;;
    --bin)        [[ $# -ge 2 ]] || die "--bin needs a path"; BIN="$2"; BIN_SET=1; shift ;;
    --manifest)   [[ $# -ge 2 ]] || die "--manifest needs a path"; MANIFEST="$2"; MANIFEST_SET=1; shift ;;
    --offline)    OFFLINE=1 ;;
    --bootstrap)  BOOTSTRAP=1 ;;
    -h|--help)    usage; exit 0 ;;
    *)            die "unknown argument: $1" ;;
  esac
  shift
done

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
[[ "$TARGET_DIR" == /* ]] || TARGET_DIR="$ROOT/$TARGET_DIR"
BIN="${BIN:-${INIT_PRO_BIN:-$TARGET_DIR/release/init-pro}}"
MANIFEST="${MANIFEST:-$TARGET_DIR/release/init-pro-release.json}"
[[ "$BIN" == /* ]] || BIN="$ROOT/$BIN"
[[ "$MANIFEST" == /* ]] || MANIFEST="$ROOT/$MANIFEST"
# Guard: a non-default binary must never overwrite the default registration.
if [[ "$BIN_SET" -eq 1 || -n "${INIT_PRO_BIN:-}" ]] && [[ "$MANIFEST_SET" -eq 0 ]]; then
  die "--bin / INIT_PRO_BIN needs an explicit --manifest (the default registration is reserved for the release binary)"
fi

MODE=build
if [[ "$VERIFY" -eq 1 ]]; then
  MODE=verify
  if [[ "$SKIP_BUILD" -eq 1 ]]; then log "note: --skip-build is implied by --verify"; fi
  if [[ "$OFFLINE" -eq 1 || "$BOOTSTRAP" -eq 1 ]]; then log "note: --offline/--bootstrap ignored in --verify mode"; fi
elif [[ "$SKIP_BUILD" -eq 1 ]]; then
  MODE=register
fi

for tool in git sha256sum stat awk sed; do
  command -v "$tool" >/dev/null 2>&1 || fail "required tool not found: $tool"
done

# ---------------------------------------------------------------------------
# git + toolchain facts (read-only)
# ---------------------------------------------------------------------------
git_commit()  { git rev-parse HEAD; }
git_describe() { git describe --tags --always --dirty 2>/dev/null || git rev-parse --short HEAD; }
git_tag()     { git describe --tags --exact-match HEAD 2>/dev/null || true; }
git_dirty()   { [[ -n "$(git status --porcelain -uno 2>/dev/null)" ]] && echo true || echo false; }
workspace_version() {
  awk '/^\[workspace\.package\]/{p=1;next} /^\[/{p=0} p && /^version[[:space:]]*=/{gsub(/"/,"",$3); print $3; exit}' "$ROOT/Cargo.toml"
}
# Last field of the binary's self-reported "<name> <version>" line (clap).
binary_version() { local v; v="$("$1" --version 2>/dev/null | awk 'NR==1{print $NF}')" || true; printf '%s' "$v"; }
file_sha256() { sha256sum "$1" | awk '{print $1}'; }
file_size()   { stat -c %s "$1"; }
mib()         { awk -v b="$1" 'BEGIN{printf "%.1f", b/1048576}'; }

# ---------------------------------------------------------------------------
# link_repos read-only verification (T0.2b, Q38) - bootstrap's verdicts
# ---------------------------------------------------------------------------
parse_lock() { # name\tsha\tpath\tpatch_marker ('-' none); path defaults to link_repos/<name>
  awk '
    function flush() {
      if (name == "") return
      if (sha == "") { print "BAD-RECORD" > "/dev/stderr"; exit 2 }
      if (path == "") path = "link_repos/" name
      if (marker == "") marker = "-"
      printf "%s\t%s\t%s\t%s\n", name, sha, path, marker
      name = ""; sha = ""; path = ""; marker = ""
    }
    /^\[\[repo\]\]/ { flush(); next }
    {
      line = $0; sub(/^[ \t]+/, "", line); sub(/[ \t]+$/, "", line)
      if (line == "" || line ~ /^#/) next
      eq = index(line, "="); if (eq == 0) next
      k = substr(line, 1, eq - 1); v = substr(line, eq + 1)
      sub(/^[ \t]+/, "", k); sub(/[ \t]+$/, "", k)
      sub(/^[ \t]+/, "", v); sub(/[ \t]+$/, "", v)
      sub(/^"/, "", v); sub(/"$/, "", v)
      if      (k == "name")          name = v
      else if (k == "sha")           sha = v
      else if (k == "path")          path = v
      else if (k == "patch_marker")  marker = v
    }
    END { flush() }
  ' "$LOCK"
}

check_link_repos() {
  [[ -f "$LOCK" ]] || fail "link_repos.lock not found: $LOCK"
  # parse_lock exits 2 on a [[repo]] record with an empty sha but still emits
  # the records BEFORE it. Feeding it through a process substitution
  # (mapfile < <(parse_lock)) swallowed that status: the prefix was verified,
  # "N pinned repos verified" was logged and the run PASSed with the trailing
  # pins unchecked. Capture first, fail on the status, then cross-check that
  # every [[repo]] header yielded exactly one record.
  local pins=() parsed nrec rec name sha path marker target head bad=0
  parsed="$(parse_lock)" || fail "link_repos.lock has a malformed [[repo]] record (empty sha): $LOCK"
  [[ -n "$parsed" ]] || fail "no [[repo]] records parsed from $LOCK"
  mapfile -t pins <<< "$parsed"
  nrec="$(grep -c '^\[\[repo\]\]' "$LOCK")" || true
  [[ ${#pins[@]} -eq "$nrec" ]] \
    || fail "link_repos.lock parse gap: ${#pins[@]} records parsed but $nrec [[repo]] headers found in $LOCK"
  for rec in "${pins[@]}"; do
    IFS=$'\t' read -r name sha path marker <<< "$rec"
    target="$ROOT/$path"
    if [[ ! -d "$target" ]]; then
      err "$name: missing $path (pin ${sha:0:12})"; bad=1; continue
    fi
    head="$(git -C "$target" rev-parse HEAD 2>/dev/null || true)"
    if [[ -z "$head" ]]; then
      err "$name: $path is not a git checkout"; bad=1; continue
    fi
    if [[ "$head" != "$sha" ]]; then
      err "$name: $path HEAD ${head:0:12} != pinned ${sha:0:12}"; bad=1
    fi
    # Tracked dirt only (-uno), exempting the pin's own patch marker: the
    # same rule bootstrap applies to materialized and symlinked trees.
    if [[ -n "$(git -C "$target" status --porcelain -uno 2>/dev/null)" ]] \
       && { [[ "$marker" == "-" ]] || [[ ! -e "$target/$marker" ]]; }; then
      err "$name: $path is dirty beyond its patch marker"; bad=1
    fi
  done
  if [[ "$bad" -ne 0 ]]; then
    fail "link_repos not at its pins (T0.2b/Q38). Materialize or repair with scripts/bootstrap-link-repos.sh (or pass --bootstrap); symlinked dev checkouts are never modified here - fix them at their source"
  fi
  log "link_repos: ${#pins[@]} pinned repos verified at their pins (read-only)"
}

# ---------------------------------------------------------------------------
# Registration (pure printf JSON; one key per line so --verify can read it
# back with sed alone - no jq/python dependency)
# ---------------------------------------------------------------------------
jstr() { local s="$1"; s="${s//\\/\\\\}"; s="${s//\"/\\\"}"; s="${s//$'\n'/\\n}"; s="${s//$'\r'/\\r}"; s="${s//$'\t'/\\t}"; printf '%s' "$s"; }
jenv() { printf '"%s": "%s"' "$1" "$(jstr "${!1:-}")"; }

write_manifest() { # $1 manifest, then KEY=VALUE pairs via the globals below
  local out="$1" tmp="$1.tmp.$$"
  mkdir -p "$(dirname "$out")"
  {
    printf '{\n'
    printf '  "schema": "%s",\n' "$(jstr "$M_SCHEMA")"
    printf '  "product": "init-pro",\n'
    printf '  "version": "%s",\n' "$(jstr "$M_VERSION")"
    printf '  "git_commit": "%s",\n' "$(jstr "$M_COMMIT")"
    printf '  "git_describe": "%s",\n' "$(jstr "$M_DESCRIBE")"
    printf '  "git_tag": "%s",\n' "$(jstr "$M_TAG")"
    printf '  "on_tag": %s,\n' "$([[ -n "$M_TAG" ]] && echo true || echo false)"
    printf '  "git_dirty": %s,\n' "$(git_dirty)"
    printf '  "build_profile": "release",\n'
    printf '  "built_at_utc": "%s",\n' "$(jstr "$M_BUILT_AT")"
    printf '  "toolchain_rustc": "%s",\n' "$(jstr "$M_RUSTC")"
    printf '  "toolchain_cargo": "%s",\n' "$(jstr "$M_CARGO")"
    if [[ -n "$M_LOCK_SHA" ]]; then printf '  "link_repos_lock_sha256": "%s",\n' "$(jstr "$M_LOCK_SHA")"
    else printf '  "link_repos_lock_sha256": null,\n'; fi
    printf '  "binary": "%s",\n' "$(jstr "$BIN")"
    printf '  "size_bytes": %d,\n' "$M_SIZE"
    printf '  "sha256": "%s",\n' "$(jstr "$M_SHA")"
    printf '  "build": {\n'
    printf '    "command": "%s",\n' "$(jstr "$M_CMD")"
    printf '    "skip_build": %s,\n' "$([[ "$MODE" == build ]] && echo false || echo true)"
    printf '    "offline": %s,\n' "$([[ "$OFFLINE" -eq 1 ]] && echo true || echo false)"
    printf '    "env": {\n'
    printf '      %s,\n' "$(jenv INIT_PRO_OFFLINE)"
    printf '      %s,\n' "$(jenv INIT_PRO_VENDOR)"
    printf '      %s\n'  "$(jenv INIT_PRO_EMBED)"
    printf '    }\n'
    printf '  }\n'
    printf '}\n'
  } > "$tmp"
  mv -f "$tmp" "$out"
}

# jget <manifest> <key>: value of a (string or bare) key, "" when absent.
jget() {
  local v
  v="$(sed -n "s/^[[:space:]]*\"$2\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\"[[:space:]]*,\{0,1\}\$/\1/p" "$1")"
  if [[ -z "$v" ]]; then
    v="$(sed -n "s/^[[:space:]]*\"$2\"[[:space:]]*:[[:space:]]*\([^,}[:space:]]*\)[[:space:]]*,\{0,1\}\$/\1/p" "$1")"
  fi
  printf '%s' "$v"
}

print_summary() { # $1 binary $2 size $3 sha256 $4 version $5 describe $6 commit $7 manifest
  echo "----"
  echo "  binary   : $1"
  printf '  size     : %s bytes (%s MiB)\n' "$2" "$(mib "$2")"
  echo "  sha256   : $3"
  echo "  version  : $4"
  echo "  git      : $5 (commit ${6:0:12})"
  echo "  manifest : $7"
}

# ---------------------------------------------------------------------------
# Modes
# ---------------------------------------------------------------------------
register_binary() { # $1 binary, $2 manifest, $3 mode
  [[ -f "$BIN" ]] || fail "binary not found: $BIN (mode=$3)"
  [[ -x "$BIN" ]] || fail "binary is not executable: $BIN"
  M_SCHEMA="init-pro-release/v1"
  M_VERSION="$(workspace_version)"
  [[ -n "$M_VERSION" ]] || fail "workspace.package.version not found in Cargo.toml"
  M_COMMIT="$(git_commit)"
  M_DESCRIBE="$(git_describe)"
  M_TAG="$(git_tag)"
  M_BUILT_AT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  M_RUSTC="$(rustc -V 2>/dev/null || echo unknown)"
  M_CARGO="$(cargo -V 2>/dev/null || echo unknown)"
  # --skip-build never runs check_link_repos, so the lock can be absent here:
  # record null explicitly (write_manifest) instead of an ambiguous "" string.
  M_LOCK_SHA="$(file_sha256 "$LOCK" 2>/dev/null || true)"
  [[ -n "$M_LOCK_SHA" ]] || warn "link_repos.lock not found at $LOCK; link_repos_lock_sha256 recorded as null (--skip-build never checks the pins)"
  M_SIZE="$(file_size "$BIN")"
  M_SHA="$(file_sha256 "$BIN")"
  if [[ "$OFFLINE" -eq 1 ]]; then M_CMD="cargo build --workspace --locked --release --offline"; else M_CMD="cargo build --workspace --locked --release"; fi
  if [[ "$3" != build ]]; then M_CMD="none (--skip-build: pre-built binary registered as found)"; fi

  # The artifact must agree with the workspace version it claims.
  local bver; bver="$(binary_version "$BIN")"
  [[ -n "$bver" ]] || fail "binary did not report a version via --version: $BIN"
  [[ "$bver" == "$M_VERSION" ]] \
    || fail "binary reports version '$bver' but Cargo.toml workspace.package.version is '$M_VERSION' (stale binary?)"
  if [[ "$(git_dirty)" == true ]]; then warn "working tree is dirty; git_dirty=true recorded in the manifest"; fi

  write_manifest "$MANIFEST"
  log "registered -> $MANIFEST"
  print_summary "$BIN" "$M_SIZE" "$M_SHA" "$M_VERSION" "$M_DESCRIBE" "$M_COMMIT" "$MANIFEST"
}

verify_manifest() { # $1 manifest
  [[ -f "$1" ]] || fail "manifest not found: $1"
  local bin sha size ver vsha vsize bver
  bin="$(jget "$1" binary)"; sha="$(jget "$1" sha256)"; size="$(jget "$1" size_bytes)"; ver="$(jget "$1" version)"
  [[ -n "$bin" && -n "$sha" && -n "$size" && -n "$ver" ]] || fail "malformed manifest: binary/sha256/size_bytes/version missing in $1"
  [[ "$sha" =~ ^[0-9a-f]{64}$ ]] || fail "malformed manifest: sha256 is not 64 hex chars"
  [[ "$size" =~ ^[0-9]+$ ]] || fail "malformed manifest: size_bytes is not a number"
  # link_repos_lock_sha256 is null when registered via --skip-build on a host
  # without link_repos.lock (build mode always has it); it is provenance only
  # and is never cross-checked against the live lock here.
  local lsha; lsha="$(jget "$1" link_repos_lock_sha256)"
  if [[ -n "$lsha" && "$lsha" != null ]]; then
    [[ "$lsha" =~ ^[0-9a-f]{64}$ ]] || fail "malformed manifest: link_repos_lock_sha256 is neither null nor 64 hex chars"
  fi
  [[ -f "$bin" ]] || fail "registered binary is missing: $bin"
  vsha="$(file_sha256 "$bin")"; vsize="$(file_size "$bin")"
  [[ "$vsha" == "$sha" ]] || fail "sha256 mismatch for $bin: registered $sha, computed $vsha"
  [[ "$vsize" == "$size" ]] || fail "size mismatch for $bin: registered $size, computed $vsize bytes"
  # Cross-check the live binary's self-reported version when it can run here.
  bver="$(binary_version "$bin")"
  if [[ -z "$bver" ]]; then
    warn "could not execute $bin for the version cross-check (foreign arch?); sha256/size verified"
  elif [[ "$bver" != "$ver" ]]; then
    fail "version mismatch: binary reports '$bver', manifest registered '$ver'"
  fi
  print_summary "$bin" "$vsize" "$vsha" "$ver" "$(jget "$1" git_describe)" "$(jget "$1" git_commit)" "$1"
}

case "$MODE" in
  build)
    command -v cargo >/dev/null 2>&1 || fail "cargo not found in PATH"
    if [[ "$BOOTSTRAP" -eq 1 ]]; then
      log "running scripts/bootstrap-link-repos.sh (opt-in materializer)"
      "$SCRIPT_DIR/bootstrap-link-repos.sh" || fail "scripts/bootstrap-link-repos.sh failed"
    fi
    check_link_repos
    CARGO_ARGS=(build --workspace --locked --release)
    if [[ "$OFFLINE" -eq 1 ]]; then CARGO_ARGS+=(--offline); fi
    log "cargo ${CARGO_ARGS[*]}"
    cargo "${CARGO_ARGS[@]}" || fail "cargo ${CARGO_ARGS[*]} failed"
    [[ -x "$BIN" ]] || fail "binary missing or not executable after build: $BIN"
    register_binary "$BIN" "$MANIFEST" build
    ;;
  register)
    register_binary "$BIN" "$MANIFEST" register
    ;;
  verify)
    verify_manifest "$MANIFEST"
    ;;
esac

echo "release-verify: PASS ($MODE; manifest $MANIFEST)"
