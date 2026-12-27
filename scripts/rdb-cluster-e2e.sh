#!/usr/bin/env bash
# Real 3-node process-level E2E gate (`init-pro server` + 2x `init-pro agent`):
#   R1: 3-node topology convergence, Leader promotion, `init-pro rdb nodes|status|health`
#   R2: Single-WAL RESP SET on Leader replicated to both Agent Followers
#   R3: SQL DDL/DML/SELECT over Hrana HTTP v2 replicated across all 3 nodes
#   R4: Distributed S3 + Extent Store inline + 40KiB chunked PUT->GET across all 3 nodes
#   R5: `init-pro kubectl` (--kubeconfig, multi-doc stdin apply, -l, describe, delete -f -) + NFSv3
#   R6: Clean SIGTERM shutdown (0 panics) + ORkv restart durability
#   R7: Multi-protocol SQL fronts (MySQL v10 + PGWire) + live second DDL propagation
#   R8: Dynamic Node departure (no SemiSync write stall) + Agent rejoin preserving monotonic node_id
#   R9: HTTPS `--tls-san` + `--token-file` + inline `certificate-authority-data` kubeconfig +
#       `/admin/k3as/topology` 401/200 Bearer auth
#   R10: Watch-driven 3-node convergence budget + clean zero-panic teardown
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${INIT_PRO_BIN:-$ROOT/target/debug/init-pro}"
PROBE="$ROOT/scripts/lib/rdb-e2e-probes.py"
if [[ ! -x "$BIN" ]]; then
  echo "[rdb-cluster-e2e] building init-pro binary..." >&2
  (cd "$ROOT" && cargo build -j 12 --bin init-pro)
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/k3as-rdb-e2e.XXXXXX")"
PIDS=()
cleanup() {
  local p
  for p in "${PIDS[@]:-}"; do
    [[ -n "$p" ]] && kill -0 "$p" 2>/dev/null && kill -TERM "$p" 2>/dev/null || true
  done
  for p in "${PIDS[@]:-}"; do
    [[ -n "$p" ]] && wait "$p" 2>/dev/null || true
  done
  [[ "${KEEP_TMP:-0}" != "1" ]] && rm -rf "$TMP"
}
trap cleanup EXIT

read -r API_PORT NFS_PORT S_REPL S_RESP S_HTTP S_EXT S_HRANA S_S3 S_MYSQL S_PG \
  K1_PORT A1_HRANA A1_S3 K2_PORT A2_HRANA A2_S3 TLS_API TLS_REPL TLS_RESP TLS_HTTP \
  RDB_TOK JOIN_ARG < <(python3 "$PROBE" alloc 20)

KC="$TMP/kubeconfig.yaml"

# --- Launch 1x Server (`--datastore-endpoint rdb-cluster://auto`) + 2x Agents ---
"$BIN" server --data-dir "$TMP/server" --bind-address 127.0.0.1 --https-listen-port "$API_PORT" \
  --datastore-endpoint "rdb-cluster://auto" --write-kubeconfig "$KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline \
  --anyhome-addr "127.0.0.1:$NFS_PORT" \
  --rdb-repl-bind "127.0.0.1:$S_REPL" --rdb-resp-bind "127.0.0.1:$S_RESP" \
  --rdb-http-bind "127.0.0.1:$S_HTTP" --rdb-extent-bind "127.0.0.1:$S_EXT" \
  --rdb-hrana-bind "127.0.0.1:$S_HRANA" --rdb-s3-bind "127.0.0.1:$S_S3" \
  --rdb-mysql-bind "127.0.0.1:$S_MYSQL" --rdb-pg-bind "127.0.0.1:$S_PG" \
  --rdb-token "$RDB_TOK" >"$TMP/server.log" 2>&1 &
SRV_PID=$!; PIDS+=("$SRV_PID")

for _ in $(seq 1 80); do
  [[ -f "$KC" ]] && "$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null 2>&1 && break
  sleep 0.1
done
"$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null || { tail -n 50 "$TMP/server.log" >&2; exit 1; }

JOIN_T0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
"$BIN" agent --data-dir "$TMP/agent1" --server "http://127.0.0.1:$API_PORT" --token "$JOIN_ARG" \
  --node-name agent-1 --node-ip 127.0.0.1 --kubelet-port "$K1_PORT" \
  --flannel-backend none --disable-network-policy --disable-proxy-tunnel --disable-agent-exec \
  --rdb-hrana-bind "127.0.0.1:$A1_HRANA" --rdb-s3-bind "127.0.0.1:$A1_S3" \
  --rdb-token "$RDB_TOK" >"$TMP/agent1.log" 2>&1 &
A1_PID=$!; PIDS+=("$A1_PID")

"$BIN" agent --data-dir "$TMP/agent2" --server "http://127.0.0.1:$API_PORT" --token "$JOIN_ARG" \
  --node-name agent-2 --node-ip 127.0.0.1 --kubelet-port "$K2_PORT" \
  --flannel-backend none --disable-network-policy --disable-proxy-tunnel --disable-agent-exec \
  --rdb-hrana-bind "127.0.0.1:$A2_HRANA" --rdb-s3-bind "127.0.0.1:$A2_S3" \
  --rdb-token "$RDB_TOK" >"$TMP/agent2.log" 2>&1 &
A2_PID=$!; PIDS+=("$A2_PID")

# --- R1: 3-node topology convergence + Leader promotion + `init-pro rdb` ---
TOPO_JSON="$TMP/topology.json"
CONVERGED=0
for _ in $(seq 1 120); do
  if "$BIN" rdb nodes --kubeconfig "$KC" -o json >"$TOPO_JSON" 2>/dev/null; then
    if python3 - "$TOPO_JSON" <<'PY'
import json, sys
t = json.load(open(sys.argv[1]))
ready = [n for n in t.get("nodes", []) if n.get("state") == "ready" and all(n.get(k) for k in ("repl_addr","resp_addr","http_addr","extent_addr"))]
sys.exit(0 if len(ready) == 3 and {"agent-1","agent-2"}.issubset({n["node_name"] for n in ready}) else 1)
PY
    then CONVERGED=1; break; fi
  fi
  sleep 0.05
done
[[ "$CONVERGED" == "1" ]] || { echo "FAIL R1: topology did not converge" >&2; cat "$TOPO_JSON" >&2 || true; exit 1; }
JOIN_MS="$(python3 -c "import time; print(int(time.monotonic()*1000) - $JOIN_T0)")"

read -r A1_RESP A1_HTTP A2_RESP A2_HTTP A2_NODE_ID < <(
  python3 - "$TOPO_JSON" <<'PY'
import json, sys
by = {n["node_name"]: n for n in json.load(open(sys.argv[1]))["nodes"]}
a2_id = by["agent-2"]["node_id"]
assert a2_id in (2, 3), f"unexpected initial agent-2 node_id: {a2_id}"
print(by["agent-1"]["resp_addr"], by["agent-1"]["http_addr"], by["agent-2"]["resp_addr"], by["agent-2"]["http_addr"], a2_id)
PY
)
STATUS_JSON="$("$BIN" rdb status --addr "http://127.0.0.1:$S_HTTP" --token "$RDB_TOK" -o json)"
python3 - "$STATUS_JSON" <<'PY'
import json, sys
st = json.loads(sys.argv[1])
assert st["node_id"] == 1 and st["role"] == "leader" and st["epoch"]["term"] >= 2, f"bad status: {st}"
PY
for h_addr in "127.0.0.1:$S_HTTP" "$A1_HTTP" "$A2_HTTP"; do
  "$BIN" rdb health --addr "http://$h_addr" >/dev/null
done
echo "OK   R1  3-node RDB topology converged in ${JOIN_MS}ms (Leader + 2 Followers, all /healthz+/readyz 200)"

# --- R2 / R3 / R4 / R5b / R7 ---
python3 "$PROBE" data-plane "$RDB_TOK" \
  "127.0.0.1:$S_RESP" "$A1_RESP" "$A2_RESP" \
  "127.0.0.1:$S_HRANA" "127.0.0.1:$A1_HRANA" "127.0.0.1:$A2_HRANA" \
  "127.0.0.1:$S_S3" "127.0.0.1:$A1_S3" "127.0.0.1:$A2_S3" \
  "127.0.0.1:$NFS_PORT" "127.0.0.1:$S_MYSQL" "127.0.0.1:$S_PG"

# --- R5: CLI (`kubectl --kubeconfig`, apply/delete -f -, describe node/cm, -l) + NFSv3 ---
"$BIN" kubectl --kubeconfig "$KC" get nodes -o wide | grep -q "agent-1"
"$BIN" kubectl --kubeconfig "$KC" describe node agent-1 | grep -q "init-pro.io/rdb-node-id="
"$BIN" kubectl --kubeconfig "$KC" get cm -n kube-system | grep -q "k3as-rdb-topology"
MULTI_YAML="$TMP/multi.yaml"
cat > "$MULTI_YAML" <<'YAML'
---
# leading comment & empty doc test
---
apiVersion: v1
kind: ConfigMap
metadata: { name: cm-alpha, namespace: default, labels: { app: e2e } }
data: { k: v1 }
---
apiVersion: v1
kind: ConfigMap
metadata: { name: cm-beta, namespace: default, labels: { app: other } }
data: { k: v2 }
---
YAML
"$BIN" kubectl --kubeconfig "$KC" apply -f - < "$MULTI_YAML" >/dev/null
SEL_OUT="$("$BIN" kubectl --kubeconfig "$KC" get cm -n default -l app=e2e)"
echo "$SEL_OUT" | grep -q "cm-alpha"
! echo "$SEL_OUT" | grep -q "cm-beta"
"$BIN" kubectl --kubeconfig "$KC" describe cm cm-alpha -n default | grep -q "v1"
"$BIN" kubectl --kubeconfig "$KC" delete -f - <<'YAML' >/dev/null
apiVersion: v1
kind: ConfigMap
metadata: { name: cm-beta, namespace: default }
YAML
! "$BIN" kubectl --kubeconfig "$KC" get cm -n default | grep -q "cm-beta"
echo "OK   R5  kubectl (--kubeconfig, multi-doc apply/delete -f -, -l, describe node/cm) + Server NFSv3 live"

# --- R8: Dynamic Node departure (no SemiSync write stall) + rejoin preserving monotonic node_id ---
kill -TERM "$A2_PID"; wait "$A2_PID" || true
"$BIN" kubectl --kubeconfig "$KC" delete node agent-2 >/dev/null
DEPARTED=0
for _ in $(seq 1 80); do
  if "$BIN" rdb nodes --kubeconfig "$KC" -o json >"$TOPO_JSON" 2>/dev/null; then
    if python3 - "$TOPO_JSON" <<'PY'
import json, sys
by = {n["node_name"]: n for n in json.load(open(sys.argv[1]))["nodes"]}
sys.exit(0 if by.get("agent-2", {}).get("state") == "departed" else 1)
PY
    then DEPARTED=1; break; fi
  fi
  sleep 0.05
done
[[ "$DEPARTED" == "1" ]] || { echo "FAIL R8: agent-2 did not transition to departed" >&2; cat "$TOPO_JSON" >&2; exit 1; }
python3 "$PROBE" resp-set "127.0.0.1:$S_RESP" "$RDB_TOK" "k3as:e2e:after-depart" "no-stall"
python3 "$PROBE" resp-get "$A1_RESP" "$RDB_TOK" "k3as:e2e:after-depart" "no-stall"

# Rejoin agent-2 on the EXACT SAME --data-dir and verify persistent node_id=3 + fresh replication!
"$BIN" agent --data-dir "$TMP/agent2" --server "http://127.0.0.1:$API_PORT" --token "$JOIN_ARG" \
  --node-name agent-2 --node-ip 127.0.0.1 --kubelet-port "$K2_PORT" \
  --flannel-backend none --disable-network-policy --disable-proxy-tunnel --disable-agent-exec \
  --rdb-hrana-bind "127.0.0.1:$A2_HRANA" --rdb-s3-bind "127.0.0.1:$A2_S3" \
  --rdb-token "$RDB_TOK" >"$TMP/agent2-rejoin.log" 2>&1 &
A2_PID=$!; PIDS+=("$A2_PID")

REJOINED=0
for _ in $(seq 1 100); do
  if "$BIN" rdb nodes --kubeconfig "$KC" -o json >"$TOPO_JSON" 2>/dev/null; then
    if python3 - "$TOPO_JSON" "$A2_NODE_ID" <<'PY'
import json, sys
t = json.load(open(sys.argv[1]))
want_id = int(sys.argv[2])
by = {n["node_name"]: n for n in t["nodes"]}
a2 = by.get("agent-2", {})
ok = (
    a2.get("state") == "ready"
    and a2.get("node_id") == want_id
    and t.get("next_node_id") == 4
    and bool(a2.get("resp_addr"))
)
sys.exit(0 if ok else 1)
PY
    then REJOINED=1; break; fi
  fi
  sleep 0.05
done
[[ "$REJOINED" == "1" ]] || { echo "FAIL R8: agent-2 did not rejoin with persistent node_id=$A2_NODE_ID" >&2; cat "$TOPO_JSON" >&2; exit 1; }
A2_RESP_NEW="$(python3 -c "import json; by={n['node_name']:n for n in json.load(open('$TOPO_JSON'))['nodes']}; print(by['agent-2']['resp_addr'])")"
python3 "$PROBE" resp-set "127.0.0.1:$S_RESP" "$RDB_TOK" "k3as:e2e:rejoin" "recovered-rejoin"
python3 "$PROBE" resp-get "$A2_RESP_NEW" "$RDB_TOK" "k3as:e2e:rejoin" "recovered-rejoin"
echo "OK   R8  Node departure updated topology without write stall; agent-2 rejoined with persistent node_id=$A2_NODE_ID (next_node_id=4)"

# --- R6: Clean SIGTERM shutdown (0 panics) + ORkv restart durability ---
kill -TERM "$A2_PID" "$A1_PID" "$SRV_PID"
wait "$A2_PID" || true; wait "$A1_PID" || true; wait "$SRV_PID" || true
PIDS=()

"$BIN" server --data-dir "$TMP/server" --bind-address 127.0.0.1 --https-listen-port "$API_PORT" \
  --datastore-endpoint "rdb-cluster://auto" --write-kubeconfig "$KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline --disable-anyhome \
  --rdb-repl-bind "127.0.0.1:$S_REPL" --rdb-resp-bind "127.0.0.1:$S_RESP" \
  --rdb-http-bind "127.0.0.1:$S_HTTP" --rdb-extent-bind "127.0.0.1:$S_EXT" \
  --rdb-token "$RDB_TOK" >"$TMP/server-restart.log" 2>&1 &
SRV2_PID=$!; PIDS+=("$SRV2_PID")
for _ in $(seq 1 80); do
  "$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null 2>&1 && break
  sleep 0.1
done
"$BIN" kubectl --kubeconfig "$KC" get cm -n default | grep -q "cm-alpha"
python3 "$PROBE" resp-get "127.0.0.1:$S_RESP" "$RDB_TOK" "k3as:e2e:kv" "replicated-value-42"
kill -TERM "$SRV2_PID"; wait "$SRV2_PID" || true; PIDS=()
echo "OK   R6  Clean SIGTERM shutdown + ORkv restart durability verified (cm-alpha & RESP key persisted)"

# --- R9: HTTPS --tls-san + --token-file + inline certificate-authority-data kubeconfig + /admin/k3as/topology 401/200 ---
TLS_KC="$TMP/tls-kubeconfig.yaml"
TOK_CSV="$TMP/tokens.csv"
ADMIN_TOK="$(python3 -c 'import secrets; print(secrets.token_hex(12))')"
printf '%s,admin,uid-1,"system:masters"\n' "$ADMIN_TOK" > "$TOK_CSV"
chmod 600 "$TOK_CSV"

"$BIN" server --data-dir "$TMP/tls-srv" --bind-address 127.0.0.1 --https-listen-port "$TLS_API" \
  --tls-san 127.0.0.1 --token-file "$TOK_CSV" --write-kubeconfig "$TLS_KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline --disable-anyhome \
  --rdb-repl-bind "127.0.0.1:$TLS_REPL" --rdb-resp-bind "127.0.0.1:$TLS_RESP" \
  --rdb-http-bind "127.0.0.1:$TLS_HTTP" --rdb-extent-bind off \
  --rdb-token "$RDB_TOK" >"$TMP/tls-srv.log" 2>&1 &
TLS_PID=$!; PIDS+=("$TLS_PID")
for _ in $(seq 1 80); do
  [[ -f "$TLS_KC" ]] && "$BIN" rdb health --addr "http://127.0.0.1:$TLS_HTTP" >/dev/null 2>&1 && break
  sleep 0.1
done
grep -q "certificate-authority:" "$TLS_KC"
"$BIN" kubectl --kubeconfig "$TLS_KC" get cm -n kube-system | grep -q "k3as-rdb-topology"
"$BIN" rdb nodes --kubeconfig "$TLS_KC" -o json | grep -q '"leader_id": 1'
TLS_KC_INLINE="$TMP/tls-kubeconfig-inline.yaml"
python3 - "$TLS_KC" "$TLS_KC_INLINE" <<'PY'
import base64, pathlib, re, sys
src = pathlib.Path(sys.argv[1]).read_text()
m = re.search(r"certificate-authority:\s*(\S+)", src)
assert m, "certificate-authority path missing"
b64 = base64.b64encode(pathlib.Path(m.group(1)).read_bytes()).decode("ascii")
inline = re.sub(r"certificate-authority:\s*\S+", f"certificate-authority-data: {b64}", src, count=1)
pathlib.Path(sys.argv[2]).write_text(inline)
PY
"$BIN" kubectl --kubeconfig "$TLS_KC_INLINE" get cm -n kube-system | grep -q "k3as-rdb-topology"
"$BIN" rdb nodes --kubeconfig "$TLS_KC_INLINE" -o json | grep -q '"leader_id": 1'
python3 "$PROBE" admin-auth "127.0.0.1:$TLS_HTTP" "$RDB_TOK"
kill -TERM "$TLS_PID"; wait "$TLS_PID" || true; PIDS=()
echo "OK   R9  HTTPS file-CA + inline CA-data kubeconfig (kubectl + rdb CLI) and /admin/k3as/topology 401/200 verified"

# --- R10: Watch convergence speed & zero panics across all logs ---
for log in "$TMP"/*.log; do
  if grep -qi "panicked at" "$log"; then
    echo "FAIL R10: panic detected in $log" >&2
    grep -i -C 5 "panicked at" "$log" >&2
    exit 1
  fi
done
[[ "$JOIN_MS" -lt 4000 ]] || { echo "FAIL R10: convergence too slow (${JOIN_MS}ms)" >&2; exit 1; }
echo "OK   R10 Watch-driven 3-node convergence (${JOIN_MS}ms) and zero-panic teardown across all logs"
echo "=== ALL 3-NODE RDB CLUSTER E2E CHECKS PASSED (R1..R10) ==="
