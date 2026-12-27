#!/usr/bin/env bash
# T0.4 acceptance: k3s CLI flag parity (Q9 matrix). Five behavioral assertions
# against the frozen baseline in plan/00-foundation-flag-matrix.md, plus a
# wired-flag surface check against the snapshots in tests/snapshots/.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="${INIT_PRO_BIN:-$TARGET_DIR/debug/init-pro}"
SNAP="$ROOT/tests/snapshots"

[[ -x "$BIN" ]] || { echo "error: $BIN not found. Run 'cargo build'." >&2; exit 1; }

pass=0; fail=0
ok()  { echo "OK   $1"; pass=$((pass+1)); }
bad() { echo "FAIL $1"; fail=$((fail+1)); }
DD="$(mktemp -d)"; out="$(mktemp)"; trap 'rm -rf "$DD" "$out"' EXIT

# ---------------------------------------------------------------------------
# (1) ACCEPT: a sample of no-op flags (Table C) is accepted without an
#     "unknown flag"/"unexpected argument" error. These are stripped pre-clap,
#     so `stage` sees only known args. Wired flags (Table A: `--cluster-cidr`
#     since T4.3) are validated by the clap schema — their surface is checked
#     in the snapshot + live-help steps below.
# ---------------------------------------------------------------------------
"$BIN" --data-dir "$DD" stage \
  --debug --rootless --service-cidr 10.0.0.0/16 --tls-san a.example --node-name n1 \
  --dry-run >"$out" 2>&1
rc=$?
if [[ $rc -eq 0 && ! "$(<"$out")" =~ unexpected\ argument|unknown ]]; then
  ok "(1) no-op flags accepted (stripped, exit 0, no unknown-flag error)"
else bad "(1) accept: rc=$rc"; sed 's/^/      /' "$out" | head -5; fi

# ---------------------------------------------------------------------------
# (4) ACCEPT-NO-OP-WARN: each no-op logs one WARN; repeats are deduped.
# ---------------------------------------------------------------------------
"$BIN" --data-dir "$DD" stage --rootless --service-cidr 10.0.0.0/16 --dry-run >"$out" 2>&1
rc=$?
n=$(grep -c 'accepted but not yet implemented; no-op' "$out" || true)
if [[ $rc -eq 0 && "$n" -eq 2 && "$(<"$out")" =~ rootless && "$(<"$out")" =~ service-cidr ]]; then
  ok "(4) two no-op flags -> two deduped WARN lines, exit 0"
else bad "(4) no-op-warn: rc=$rc lines=$n"; fi
"$BIN" --data-dir "$DD" stage --rootless --rootless --dry-run >"$out" 2>&1
n=$(grep -c 'accepted but not yet implemented; no-op' "$out" || true)
if [[ "$n" -eq 1 ]]; then ok "(4b) repeated no-op flag deduped to one WARN"; else bad "(4b) dedup: lines=$n"; fi

# ---------------------------------------------------------------------------
# (3) FATAL: each conflict rule (Table B) exits non-zero with parity message.
# ---------------------------------------------------------------------------
chk_fatal() { # desc expected_substr -- args...
  local desc="$1" sub="$2"; shift 3
  local r=0
  "$BIN" --data-dir "$DD" "$@" >"$out" 2>&1 || r=$?
  if [[ $r -ne 0 && "$(<"$out")" == *"$sub"* ]]; then ok "$desc"
  else bad "$desc (rc=$r)"; sed 's/^/      /' "$out"|head -2; fi
}
chk_fatal "(3a) cluster-reset-restore-path needs cluster-reset" "--cluster-reset required with --cluster-reset-restore-path" -- server --cluster-reset-restore-path /x
chk_fatal "(3b) disable-apiserver x datastore-endpoint" "cannot use --disable-apiserver with --datastore-endpoint" -- server --disable-apiserver --datastore-endpoint mysql://x
chk_fatal "(3c) disable-etcd x datastore-endpoint" "cannot use --disable-etcd with --datastore-endpoint" -- server --server https://x --disable-etcd --datastore-endpoint mysql://x
chk_fatal "(3d) disable-etcd needs server" "--server is required with --disable-etcd" -- server --disable-etcd
chk_fatal "(3e) unknown --disable token" "unknown disable item" -- server --disable bogus
chk_fatal "(3f) agent token required" "--token is required" -- agent
chk_fatal "(3g) agent server required" "--server is required" -- agent --token secret

# ---------------------------------------------------------------------------
# (2) WIRED HONORED: --data-dir changes the resolved dir (stage --dry-run);
#     a known --disable set passes validation (server reaches "ready").
# ---------------------------------------------------------------------------
"$BIN" --data-dir "$DD" stage --dry-run >"$out" 2>&1
if grep -q "data-dir: $DD" "$out"; then ok "(2a) --data-dir honored"; else bad "(2a) data-dir not honored"; fi
# server with a known disable token must NOT trip the unknown-disable fatal:
# it should start and block (alive after 0.6s => validation passed).
"$BIN" --data-dir "$DD" server --disable coredns,servicelb,traefik >"$out" 2>&1 &
SRV=$!; sleep 0.6
if kill -0 "$SRV" 2>/dev/null; then ok "(2b) --disable known token accepted (server reached ready)"
else
  if grep -q "unknown disable item" "$out"; then bad "(2b) known disable rejected"
  else ok "(2b) --disable known token accepted"; fi
fi
kill -TERM "$SRV" 2>/dev/null || true; wait "$SRV" 2>/dev/null || true

# ---------------------------------------------------------------------------
# (5) ENV PARITY: INIT_PRO_DATA_DIR honored; unknown K3S_DATA_DIR ignored.
# ---------------------------------------------------------------------------
DD2="$(mktemp -d)"
INIT_PRO_DATA_DIR="$DD2" "$BIN" stage --dry-run >"$out" 2>&1
if grep -q "data-dir: $DD2" "$out"; then ok "(5a) INIT_PRO_DATA_DIR env parity honored"; else bad "(5a) INIT_PRO_DATA_DIR not honored"; fi
K3S_DATA_DIR="/must-be-ignored" "$BIN" stage --dry-run >"$out" 2>&1
if grep -q "data-dir: /must-be-ignored" "$out"; then bad "(5b) K3S_DATA_DIR leaked (must be ignored)"; else ok "(5b) unknown K3S_DATA_DIR env ignored"; fi
rm -rf "$DD2"

# ---------------------------------------------------------------------------
# Wired-flag surface: every Table-A flag appears in the frozen --help snapshot.
# ---------------------------------------------------------------------------
check_help() { # snapshot scope flags...
  local snap="$1" scope="$2"; shift 2; local text; text="$(<"$snap")"; local missing=()
  for f in "$@"; do [[ "$text" == *"$f"* ]] || missing+=("$f"); done
  if [[ ${#missing[@]} -eq 0 ]]; then ok "($scope) snapshot lists all wired flags"
  else bad "($scope) missing: ${missing[*]}"; fi
}
check_help "$SNAP/server-help.txt" "server" \
  --config --data-dir --debug --token --server --prefer-bundled-bin \
  --bind-address --https-listen-port \
  --disable --disable-etcd --disable-apiserver --disable-agent \
  --disable-controller-manager --disable-scheduler --disable-cloud-controller \
  --disable-kube-proxy --disable-network-policy --disable-helm-controller \
  --datastore-endpoint --cluster-init --kube-scheduler-arg
check_help "$SNAP/agent-help.txt" "agent" \
  --config --data-dir --debug --token --server --prefer-bundled-bin --node-name

# ---------------------------------------------------------------------------
# T4.3 Scope A (Q34) live-help surface: the new pod-network flags are wired
# on the subcommands that consume them. Checked against LIVE `--help` output
# (the frozen snapshots in tests/snapshots/ predate T4.3 and must not be
# regenerated by this workstream).
# ---------------------------------------------------------------------------
live_help() { # scope subcommand flags...
  local scope="$1" sub="$2"; shift 2
  "$BIN" "$sub" --help >"$out" 2>&1 || { bad "($scope) $sub --help rc=$?"; return; }
  local missing=() f
  for f in "$@"; do [[ "$(<"$out")" == *"$f"* ]] || missing+=("$f"); done
  if [[ ${#missing[@]} -eq 0 ]]; then ok "($scope) live --help lists new flags"
  else bad "($scope) live --help missing: ${missing[*]}"; fi
}
live_help "t43-server" server --cluster-cidr
live_help "t43-agent" agent --cluster-cidr --flannel-backend --flannel-iface --flannel-conf

# ---------------------------------------------------------------------------
# T-anyhome (Q36) live-help surface: the embedded anyhome workspace flags
# are wired on `server` (the only subcommand that hosts the NFS plane).
# Same LIVE `--help` doctrine as the T4.3 block above -- the frozen
# snapshots predate the flag and must not be regenerated here.
# ---------------------------------------------------------------------------
live_help "t-anyhome" server --anyhome-addr --disable-anyhome

# ---------------------------------------------------------------------------
# T6.3 (Q40) live-help surface: the embedded image-registry flags are wired
# on `server` (the only subcommand that hosts the V2 registry plane).
# ---------------------------------------------------------------------------
live_help "t-registry" server --registry-addr --disable-registry --registry-tag-retention --registry-keep-tag

# ---------------------------------------------------------------------------
# T4.11 (Q48) live-help surface: the container-engine backend selector is
# wired on both node roles (server embeds an agent; agent joins).
# ---------------------------------------------------------------------------
live_help "t-engine-server" server --container-engine
live_help "t-engine-agent" agent --container-engine

# ---------------------------------------------------------------------------
# T4.13 (Q53) live-help surface: the builtin image-store quota knob is wired
# on `agent` (the role that runs the built-in engine's image store).
# ---------------------------------------------------------------------------
live_help "t413-agent" agent --builtin-image-quota --registry-addr

# ---------------------------------------------------------------------------
# T4.14 (Q55) live-help surface: the rootfs source selector is wired on
# `agent` (host-rootfs default; image chain stays opt-in).
# ---------------------------------------------------------------------------
live_help "t414-agent" agent --builtin-rootfs

# ---------------------------------------------------------------------------
# T7.2 (Q61) live-help surface: the whole-GPU inventory source selector is
# wired on `agent` (auto default; fake:<resource>:<count> for fake scope).
# ---------------------------------------------------------------------------
live_help "t72-agent" agent --gpu-inventory

# ---------------------------------------------------------------------------
# T7.7 (Q63) live-help surface: the node-level MANDATORY Agent hardening
# switch is wired on `agent` (legacy Agents stay Pending, never spawned).
# ---------------------------------------------------------------------------
live_help "t77-agent" agent --agent-require-sandbox

# ---------------------------------------------------------------------------
# T8.3 (Q56) live-help surface: the embedded CI/CD pipeline plane (default-on,
# --disable-pipeline opt-out) is wired on `server` (the controller manager
# lives there).
# ---------------------------------------------------------------------------
live_help "t83" server --disable-pipeline --pipeline-dir

# ---------------------------------------------------------------------------
# T1.3a (Q47) live-help surface: the auth/TLS opt-ins are wired on `server`
# (--token-file CSV authn, repeatable --tls-san). The frozen snapshots
# predate the flags; checked against LIVE --help like the blocks above.
# ---------------------------------------------------------------------------
live_help "t78-auth" server --token-file --tls-san

# ---------------------------------------------------------------------------
# T4.3 Scope C (Q44/S51) live-help surface: --service-cidr is now wired on
# `server` (ClusterIP allocation pool; default 10.43.0.0/16). It remains
# accept-no-op-warn on agent/stage (tls-san precedent).
# ---------------------------------------------------------------------------
live_help "t79-service-cidr" server --service-cidr

# ---------------------------------------------------------------------------
# T4.4 (Q64) live-help surface: NetworkPolicy enforcement is NODE-side —
# `--disable-network-policy` is wired on `agent` (the iptables keeper
# lives there); the `server` copy is accept-noop-warn (checked above in
# the wired server set, t-anyhome/t78-era rows).
# ---------------------------------------------------------------------------
live_help "t80-netpol" agent --disable-network-policy

# ---------------------------------------------------------------------------
# T4.5 (Q65) live-help surface: the reverse relay tunnel dialer is
# NODE-side — `--disable-proxy-tunnel` is an init-pro EXTENSION wired on
# `agent` only (k3s has no equivalent; the `--disable-agent-exec`
# precedent: extension flags stay OUT of the noop table entirely).
# ---------------------------------------------------------------------------
live_help "t81-proxy-tunnel" agent --disable-proxy-tunnel

# ---------------------------------------------------------------------------
# T5.5 S41 slice (Q32) live-help surface: `--ingress-listen` opts `server`
# into the openrusty Ingress gateway (default off). init-pro EXTENSION flag
# (k3s has no equivalent; stays OUT of the noop table -- the
# `--disable-proxy-tunnel` precedent); frozen snapshots are not regenerated.
# ---------------------------------------------------------------------------
live_help "t55-ingress" server --ingress-listen
live_help "t55-ingress-tls" server --ingress-tls-listen --ingress-tls-san --llm-router-listen --write-kubeconfig
live_help "t55-llm-agent" agent --llm-router-listen
if "$BIN" kubectl --help >/dev/null 2>&1; then ok "(cli-kubectl) init-pro kubectl --help exits 0"
else bad "(cli-kubectl) init-pro kubectl --help failed"; fi
live_help "rdb-server" server --disable-rdb --rdb-repl-bind --rdb-resp-bind --rdb-http-bind --rdb-extent-bind --rdb-hrana-bind --rdb-s3-bind
live_help "rdb-agent" agent --disable-rdb --rdb-repl-bind --rdb-resp-bind --rdb-http-bind --rdb-extent-bind
if "$BIN" rdb --help >/dev/null 2>&1; then ok "(cli-rdb) init-pro rdb --help exits 0"
else bad "(cli-rdb) init-pro rdb --help failed"; fi

echo "----"
echo "parity: $pass passed, $fail failed"
[[ $fail -eq 0 ]]
