#!/usr/bin/env bash
# Real 3-node process-level E2E gate (`init-pro server` + 2x `init-pro agent`):
#   R1: 3-node topology convergence (`kube-system/k3as-rdb-topology`), Leader promotion,
#       `init-pro rdb nodes|status|health`
#   R2: Single-WAL RESP SET on Leader replicated to both Agent Followers
#   R3: Real SQL DDL/DML/SELECT over Hrana HTTP v2 replicated across all 3 nodes
#   R4: Real distributed S3 + Extent Store PUT (inline + 40KiB chunked) on Leader ->
#       byte-identical GET from both Agent Followers
#   R5: `init-pro kubectl` (--kubeconfig, multi-doc stdin apply, -l, nodes/cm) +
#       Server embedded `anyhome` NFSv3 MOUNTv3 NULL probe alongside RDB
#   R6: Clean SIGTERM shutdown (0 panics) + Server restart durability on ORkv disk
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${INIT_PRO_BIN:-$ROOT/target/debug/init-pro}"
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

read -r API_PORT NFS_PORT S_REPL S_RESP S_HTTP S_EXT S_HRANA S_S3 K1_PORT A1_HRANA A1_S3 K2_PORT A2_HRANA A2_S3 RDB_TOK JOIN_ARG < <(
  python3 - <<'PY'
import secrets, socket
socks = [socket.socket(socket.AF_INET, socket.SOCK_STREAM) for _ in range(14)]
for s in socks: s.bind(("127.0.0.1", 0))
ports = [str(s.getsockname()[1]) for s in socks]
for s in socks: s.close()
print(" ".join(ports + [secrets.token_hex(12), secrets.token_hex(8)]))
PY
)

KC="$TMP/kubeconfig.yaml"
echo "[rdb-cluster-e2e] tmp=$TMP api=127.0.0.1:$API_PORT nfs=127.0.0.1:$NFS_PORT s_http=127.0.0.1:$S_HTTP"

"$BIN" server --data-dir "$TMP/server" --bind-address 127.0.0.1 --https-listen-port "$API_PORT" \
  --datastore-endpoint "rdb-cluster://auto" --write-kubeconfig "$KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline \
  --anyhome-addr "127.0.0.1:$NFS_PORT" \
  --rdb-repl-bind "127.0.0.1:$S_REPL" --rdb-resp-bind "127.0.0.1:$S_RESP" \
  --rdb-http-bind "127.0.0.1:$S_HTTP" --rdb-extent-bind "127.0.0.1:$S_EXT" \
  --rdb-hrana-bind "127.0.0.1:$S_HRANA" --rdb-s3-bind "127.0.0.1:$S_S3" \
  --rdb-token "$RDB_TOK" >"$TMP/server.log" 2>&1 &
SRV_PID=$!; PIDS+=("$SRV_PID")

for _ in $(seq 1 60); do
  [[ -f "$KC" ]] && "$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null 2>&1 && break
  sleep 0.25
done
"$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null || { tail -n 60 "$TMP/server.log" >&2; exit 1; }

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
for _ in $(seq 1 80); do
  if "$BIN" rdb nodes --kubeconfig "$KC" -o json >"$TOPO_JSON" 2>/dev/null; then
    if python3 - "$TOPO_JSON" <<'PY'
import json, sys
t = json.load(open(sys.argv[1]))
ready = [n for n in t.get("nodes", []) if n.get("state") == "ready" and all(n.get(k) for k in ("repl_addr","resp_addr","http_addr","extent_addr"))]
sys.exit(0 if len(ready) == 3 and {"agent-1","agent-2"}.issubset({n["node_name"] for n in ready}) else 1)
PY
    then CONVERGED=1; break; fi
  fi
  sleep 0.25
done
if [[ "$CONVERGED" != "1" ]]; then
  echo "[rdb-cluster-e2e] FAIL R1: 3-node topology did not converge" >&2
  cat "$TOPO_JSON" >&2 || true; tail -n 30 "$TMP/server.log" "$TMP/agent1.log" "$TMP/agent2.log" >&2
  exit 1
fi

read -r A1_RESP A1_HTTP A2_RESP A2_HTTP < <(
  python3 - "$TOPO_JSON" <<'PY'
import json, sys
by = {n["node_name"]: n for n in json.load(open(sys.argv[1]))["nodes"]}
print(by["agent-1"]["resp_addr"], by["agent-1"]["http_addr"], by["agent-2"]["resp_addr"], by["agent-2"]["http_addr"])
PY
)
"$BIN" rdb nodes --kubeconfig "$KC"
"$BIN" rdb status --addr "http://127.0.0.1:$S_HTTP" --token "$RDB_TOK"
STATUS_JSON="$("$BIN" rdb status --addr "http://127.0.0.1:$S_HTTP" --token "$RDB_TOK" -o json)"
python3 - "$STATUS_JSON" <<'PY'
import json, sys
st = json.loads(sys.argv[1])
assert st["node_id"] == 1 and st["role"] == "leader" and st["epoch"]["term"] >= 2, f"bad status: {st}"
print(f"[R1 PASS] server node_id=1 role={st['role']} term={st['epoch']['term']} conf_ver={st['epoch']['conf_ver']}")
PY
for h_addr in "127.0.0.1:$S_HTTP" "$A1_HTTP" "$A2_HTTP"; do
  "$BIN" rdb health --addr "http://$h_addr" >/dev/null
done
echo "[R1 PASS] all 3 nodes passed /healthz + /readyz"

# --- R2 / R3 / R4 / R5b: RESP Single-WAL + SQL Hrana + S3/Extent + NFSv3 ---
python3 - "$RDB_TOK" "127.0.0.1:$S_RESP" "$A1_RESP" "$A2_RESP" \
  "127.0.0.1:$S_HRANA" "127.0.0.1:$A1_HRANA" "127.0.0.1:$A2_HRANA" \
  "127.0.0.1:$S_S3" "127.0.0.1:$A1_S3" "127.0.0.1:$A2_S3" "127.0.0.1:$NFS_PORT" <<'PY'
import hashlib, json, socket, struct, sys, time, urllib.request

tok, s_resp, a1_resp, a2_resp, s_hrana, a1_hrana, a2_hrana, s_s3, a1_s3, a2_s3, nfs_addr = sys.argv[1:12]

def resp_enc(args):
    return b"".join([f"*{len(args)}\r\n".encode()] + [f"${len(a.encode())}\r\n".encode() + a.encode() + b"\r\n" for a in args])

def resp_exec(addr, args):
    h, p = addr.rsplit(":", 1)
    with socket.create_connection((h, int(p)), timeout=5) as s:
        s.sendall(resp_enc(["AUTH", tok]))
        assert s.recv(4096).startswith(b"+OK"), f"AUTH failed on {addr}"
        s.sendall(resp_enc(args))
        return s.recv(4096).decode(errors="replace")

# R2: RESP Single-WAL replication
assert resp_exec(s_resp, ["SET", "k3as:e2e:kv", "replicated-value-42"]).startswith("+OK")
for label, addr in [("agent-1", a1_resp), ("agent-2", a2_resp)]:
    got = ""
    for _ in range(50):
        got = resp_exec(addr, ["GET", "k3as:e2e:kv"])
        if "replicated-value-42" in got: break
        time.sleep(0.05)
    assert "replicated-value-42" in got, f"R2 FAIL on {label}: {got!r}"
print("[R2 PASS] RESP SET on Leader replicated via Single-WAL to both Agent Followers")

# R3: SQL over Hrana HTTP v2 replicated across all 3 nodes
def hrana_sql(addr, stmts):
    payload = json.dumps({"requests": [{"type": "execute", "stmt": {"sql": q}} for q in stmts]}).encode()
    req = urllib.request.Request(f"http://{addr}/v2/pipeline", data=payload, method="POST",
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {tok}"})
    with urllib.request.urlopen(req, timeout=5) as r:
        assert r.status == 200
        return json.loads(r.read().decode())

res_w = hrana_sql(s_hrana, [
    "CREATE TABLE IF NOT EXISTS e2e_items (id INTEGER PRIMARY KEY, name TEXT)",
    "INSERT INTO e2e_items (id, name) VALUES (1, 'orkv-cluster-ok')",
])
assert all(x.get("type") == "ok" for x in res_w.get("results", [])), f"Hrana write error: {res_w}"
for label, addr in [("server", s_hrana), ("agent-1", a1_hrana), ("agent-2", a2_hrana)]:
    ok, last = False, None
    for _ in range(60):
        last = hrana_sql(addr, ["SELECT id, name FROM e2e_items WHERE id = 1"])
        rows = last.get("results", [{}])[0].get("response", {}).get("result", {}).get("rows", [])
        if rows and any(c.get("value") == "orkv-cluster-ok" for c in rows[0]):
            ok = True; break
        time.sleep(0.1)
    assert ok, f"R3 FAIL on {label} ({addr}): {last}"
print("[R3 PASS] SQL Hrana DDL+INSERT on Leader replicated and readable on all 3 nodes")

# R4: S3 + Extent Store PUT on Leader -> GET from both Agent Followers
def s3_req(addr, method, path, data=None):
    req = urllib.request.Request(f"http://{addr}{path}", data=data, method=method,
        headers={"Authorization": f"Bearer {tok}"})
    with urllib.request.urlopen(req, timeout=10) as r:
        return r.status, r.read()

assert s3_req(s_s3, "PUT", "/e2e-bucket", b"")[0] in (200, 204)
small_body = b"k3as-distributed-inline-object"
large_body = b"K3AS-EXTENT-CHUNK-DATA-0123456789abcdef" * 1024  # 40 KiB (>16KiB inline threshold)
large_sha = hashlib.sha256(large_body).hexdigest()
assert s3_req(s_s3, "PUT", "/e2e-bucket/inline.txt", small_body)[0] in (200, 204)
assert s3_req(s_s3, "PUT", "/e2e-bucket/chunked.bin", large_body)[0] in (200, 204)

for label, addr in [("agent-1", a1_s3), ("agent-2", a2_s3)]:
    got_s, got_l = b"", b""
    for _ in range(50):
        try:
            _, got_s = s3_req(addr, "GET", "/e2e-bucket/inline.txt")
            _, got_l = s3_req(addr, "GET", "/e2e-bucket/chunked.bin")
            if got_s == small_body and hashlib.sha256(got_l).hexdigest() == large_sha: break
        except Exception:
            pass
        time.sleep(0.05)
    assert got_s == small_body, f"R4 FAIL small object on {label}"
    assert hashlib.sha256(got_l).hexdigest() == large_sha, f"R4 FAIL 40KiB extent object on {label}"
print(f"[R4 PASS] S3 inline + 40KiB Extent objects PUT on Leader verified byte-for-byte on both Agents (sha256={large_sha[:12]})")

# R5b: Server embedded anyhome NFSv3 SunRPC MOUNTv3 NULL probe live alongside RDB
h, p = nfs_addr.rsplit(":", 1)
xid = 0x12345678
call = struct.pack("!IIIIIIIIII", xid, 0, 2, 100005, 3, 0, 0, 0, 0, 0)
with socket.create_connection((h, int(p)), timeout=5) as s:
    s.sendall(struct.pack("!I", 0x80000000 | len(call)) + call)
    ln = struct.unpack("!I", s.recv(4))[0] & 0x7FFFFFFF
    rxid, mtype, rstat, _vf, _vl, astat = struct.unpack("!IIIIII", s.recv(ln)[:24])
    assert rxid == xid and mtype == 1 and rstat == 0 and astat == 0
print(f"[R5b PASS] Server embedded anyhome NFSv3 MOUNTv3 NULL probe live at {nfs_addr}")
PY

# --- R5a: CLI (`init-pro kubectl` + `--kubeconfig` + multi-doc stdin apply + `-l`) ---
"$BIN" kubectl --kubeconfig "$KC" get nodes -o wide | grep -q "agent-1"
"$BIN" kubectl --kubeconfig "$KC" get nodes -o wide | grep -q "agent-2"
"$BIN" kubectl --kubeconfig "$KC" get cm -n kube-system | grep -q "k3as-rdb-topology"
"$BIN" kubectl --kubeconfig "$KC" apply -f - <<'YAML'
apiVersion: v1
kind: ConfigMap
metadata: { name: cm-alpha, namespace: default, labels: { app: e2e } }
data: { k: v1 }
---
apiVersion: v1
kind: ConfigMap
metadata: { name: cm-beta, namespace: default, labels: { app: other } }
data: { k: v2 }
YAML
SEL_OUT="$("$BIN" kubectl --kubeconfig "$KC" get cm -n default -l app=e2e)"
echo "$SEL_OUT" | grep -q "cm-alpha"
! echo "$SEL_OUT" | grep -q "cm-beta"
echo "[R5a PASS] init-pro kubectl (--kubeconfig, multi-doc stdin apply, -l, nodes/cm) verified"

# --- R6: Clean SIGTERM shutdown (0 panics) + Server restart durability ---
kill -TERM "$A2_PID" "$A1_PID" "$SRV_PID"
wait "$A2_PID" || true; wait "$A1_PID" || true; wait "$SRV_PID" || true
PIDS=()
for log in "$TMP/server.log" "$TMP/agent1.log" "$TMP/agent2.log"; do
  if grep -qi "panicked at" "$log"; then grep -i -C 5 "panicked at" "$log" >&2; exit 1; fi
done

"$BIN" server --data-dir "$TMP/server" --bind-address 127.0.0.1 --https-listen-port "$API_PORT" \
  --datastore-endpoint "rdb-cluster://auto" --write-kubeconfig "$KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline --disable-anyhome \
  --rdb-repl-bind "127.0.0.1:$S_REPL" --rdb-resp-bind "127.0.0.1:$S_RESP" \
  --rdb-http-bind "127.0.0.1:$S_HTTP" --rdb-extent-bind "127.0.0.1:$S_EXT" \
  --rdb-token "$RDB_TOK" >"$TMP/server-restart.log" 2>&1 &
SRV2_PID=$!; PIDS+=("$SRV2_PID")

for _ in $(seq 1 60); do
  "$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null 2>&1 && break
  sleep 0.25
done
"$BIN" kubectl --kubeconfig "$KC" get cm -n default | grep -q "cm-alpha"
python3 - "$RDB_TOK" "127.0.0.1:$S_RESP" <<'PY'
import socket, sys
tok, addr = sys.argv[1], sys.argv[2]
enc = lambda a: (f"*{len(a)}\r\n" + "".join(f"${len(x)}\r\n{x}\r\n" for x in a)).encode()
h, p = addr.rsplit(":", 1)
with socket.create_connection((h, int(p)), timeout=5) as s:
    s.sendall(enc(["AUTH", tok])); assert s.recv(4096).startswith(b"+OK")
    s.sendall(enc(["GET", "k3as:e2e:kv"]))
    assert "replicated-value-42" in s.recv(4096).decode(errors="replace")
PY
kill -TERM "$SRV2_PID"; wait "$SRV2_PID" || true; PIDS=()
if grep -qi "panicked at" "$TMP/server-restart.log"; then grep -i -C 5 "panicked at" "$TMP/server-restart.log" >&2; exit 1; fi
echo "[R6 PASS] Clean SIGTERM shutdown (0 panics) + ORkv restart durability verified"
echo "=== ALL 3-NODE RDB CLUSTER E2E CHECKS PASSED (R1..R6) ==="
