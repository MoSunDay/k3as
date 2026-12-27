#!/usr/bin/env bash
# Live performance-gate & CLI parity E2E suite (P1..P5):
#   P1: anyhome reactive watch workspace materialization latency (<< 5000ms legacy poll) + NFSv3 live
#   P2: kubectl 64-doc multi-doc concurrent pipelined apply/delete -f (dep-ordered NS + 64 CM) vs serial
#   P3: RDB watch-driven 3-node topology convergence latency + Agent Node annotations
#   P4: k3as symlink multicall + TLS file-CA & inline certificate-authority-data kubeconfig +
#       describe (Node/Deploy/Service/ConfigMap/Secret redacted) + leading flags + delete -f - + admin 401/200
#   P5: Follower non-DDL 200-KV write burst + DML MVCC floor visibility + live DDL propagation + Keep-Alive batch
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${INIT_PRO_BIN:-$ROOT/target/debug/init-pro}"
PROBE="$ROOT/scripts/lib/rdb-e2e-probes.py"
if [[ ! -x "$BIN" ]]; then
  echo "[perf-and-cli-e2e] building init-pro binary..." >&2
  (cd "$ROOT" && cargo build -j 12 --bin init-pro)
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/k3as-perf-cli-e2e.XXXXXX")"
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

read -r API_PORT NFS_PORT S_REPL S_RESP S_HTTP S_HRANA K1_PORT A1_HRANA K2_PORT A2_HRANA \
  TLS_API TLS_REPL TLS_RESP TLS_HTTP RDB_TOK JOIN_ARG < <(python3 "$PROBE" alloc 14)

KC="$TMP/kubeconfig.yaml"
K3AS_LINK="$TMP/k3as"
ln -s "$BIN" "$K3AS_LINK"

# --- Launch live Server (`rdb-cluster://auto` + embedded `anyhome` NFSv3) ---
"$BIN" server --data-dir "$TMP/server" --bind-address 127.0.0.1 --https-listen-port "$API_PORT" \
  --datastore-endpoint "rdb-cluster://auto" --write-kubeconfig "$KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline \
  --anyhome-addr "127.0.0.1:$NFS_PORT" \
  --rdb-repl-bind "127.0.0.1:$S_REPL" --rdb-resp-bind "127.0.0.1:$S_RESP" \
  --rdb-http-bind "127.0.0.1:$S_HTTP" --rdb-extent-bind off \
  --rdb-hrana-bind "127.0.0.1:$S_HRANA" --rdb-token "$RDB_TOK" >"$TMP/server.log" 2>&1 &
SRV_PID=$!; PIDS+=("$SRV_PID")

for _ in $(seq 1 80); do
  [[ -f "$KC" ]] && "$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null 2>&1 && break
  sleep 0.1
done
"$BIN" rdb health --addr "http://127.0.0.1:$S_HTTP" >/dev/null || { tail -n 40 "$TMP/server.log" >&2; exit 1; }

# --- P1: anyhome reactive watch materialization latency + NFSv3 live ---
python3 "$PROBE" nfs-null "127.0.0.1:$NFS_PORT"
P1_T0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
"$BIN" kubectl --kubeconfig "$KC" apply -f - <<'YAML' >/dev/null
apiVersion: v1
kind: Pod
metadata:
  name: p1-watch-pod
  namespace: default
  annotations:
    init-pro.io/anyhome: rw
spec:
  containers:
  - name: app
    image: busybox
YAML
P1_DIR="$TMP/server/anyhome/fs/pod/default/p1-watch-pod"
P1_OK=0
for _ in $(seq 1 100); do
  if [[ -d "$P1_DIR" ]]; then P1_OK=1; break; fi
  sleep 0.01
done
P1_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $P1_T0))")"
[[ "$P1_OK" == "1" ]] || { echo "FAIL P1: anyhome workspace $P1_DIR not materialized" >&2; exit 1; }
[[ "$P1_MS" -lt 1000 ]] || { echo "FAIL P1: reactive watch too slow (${P1_MS}ms)" >&2; exit 1; }
P1_X="$(python3 -c "print(f'{5000.0 / max(1, $P1_MS):.1f}')")"
echo "OK   P1  anyhome reactive watch materialized Pod workspace in ${P1_MS}ms (${P1_X}x vs 5000ms legacy poll) + NFSv3 live"

# --- P2: kubectl 64-doc multi-doc concurrent apply/delete -f vs serial single-doc applies ---
python3 - "$TMP" <<'PY'
import pathlib, sys
tmp = pathlib.Path(sys.argv[1])
docs = ["apiVersion: v1\nkind: Namespace\nmetadata:\n  name: p2-batch\n"]
ser_dir = tmp / "ser_cms"
ser_dir.mkdir(exist_ok=True)
for i in range(64):
    cm = (
        f"apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cm-{i:02d}\n"
        f"  namespace: p2-batch\n  labels:\n    suite: p2\ndata:\n  idx: \"{i}\"\n"
    )
    docs.append(cm)
    (ser_dir / f"cm-{i:02d}.yaml").write_text(
        cm.replace("namespace: p2-batch", "namespace: default").replace(f"name: cm-{i:02d}", f"name: ser-cm-{i:02d}")
    )
(tmp / "multi64.yaml").write_text("\n---\n".join(docs))
PY

P2_S0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
for f in "$TMP"/ser_cms/cm-*.yaml; do
  "$BIN" kubectl --kubeconfig "$KC" apply -f "$f" >/dev/null
done
P2_SER_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $P2_S0))")"

P2_B0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
BATCH_OUT="$("$BIN" kubectl --kubeconfig "$KC" apply -f "$TMP/multi64.yaml")"
P2_BATCH_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $P2_B0))")"

OUT_LINES="$(printf '%s\n' "$BATCH_OUT" | wc -l)"
[[ "$OUT_LINES" -eq 65 ]] || { echo "FAIL P2: expected 65 apply output lines, got $OUT_LINES" >&2; exit 1; }
CM_COUNT="$("$BIN" kubectl --kubeconfig "$KC" get cm -n p2-batch -l suite=p2 | grep -c '^cm-' || true)"
[[ "$CM_COUNT" -eq 64 ]] || { echo "FAIL P2: expected 64 ConfigMaps in p2-batch, got $CM_COUNT" >&2; exit 1; }
"$BIN" kubectl --kubeconfig "$KC" delete -f "$TMP/multi64.yaml" >/dev/null
LEFT_COUNT="$("$BIN" kubectl --kubeconfig "$KC" get cm -n p2-batch 2>/dev/null | grep -c '^cm-' || true)"
[[ "$LEFT_COUNT" -eq 0 ]] || { echo "FAIL P2: expected 0 ConfigMaps after delete -f, got $LEFT_COUNT" >&2; exit 1; }
P2_X="$(python3 -c "print(f'{$P2_SER_MS / max(1, $P2_BATCH_MS):.1f}')")"
python3 -c "assert $P2_BATCH_MS < $P2_SER_MS, 'batch must beat serial'"
echo "OK   P2  kubectl 64-doc dep-ordered apply/delete -f lossless (${P2_BATCH_MS}ms vs ${P2_SER_MS}ms serial, ${P2_X}x)"

# --- P3: RDB watch-driven 3-node topology convergence ---
P3_T0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
"$BIN" agent --data-dir "$TMP/agent1" --server "http://127.0.0.1:$API_PORT" --token "$JOIN_ARG" \
  --node-name p3-agent-1 --node-ip 127.0.0.1 --kubelet-port "$K1_PORT" \
  --flannel-backend none --disable-network-policy --disable-proxy-tunnel --disable-agent-exec \
  --rdb-hrana-bind "127.0.0.1:$A1_HRANA" --rdb-token "$RDB_TOK" >"$TMP/agent1.log" 2>&1 &
A1_PID=$!; PIDS+=("$A1_PID")

"$BIN" agent --data-dir "$TMP/agent2" --server "http://127.0.0.1:$API_PORT" --token "$JOIN_ARG" \
  --node-name p3-agent-2 --node-ip 127.0.0.1 --kubelet-port "$K2_PORT" \
  --flannel-backend none --disable-network-policy --disable-proxy-tunnel --disable-agent-exec \
  --rdb-hrana-bind "127.0.0.1:$A2_HRANA" --rdb-token "$RDB_TOK" >"$TMP/agent2.log" 2>&1 &
A2_PID=$!; PIDS+=("$A2_PID")

TOPO_JSON="$TMP/topo.json"
P3_OK=0
for _ in $(seq 1 120); do
  if "$BIN" rdb nodes --kubeconfig "$KC" -o json >"$TOPO_JSON" 2>/dev/null; then
    if python3 - "$TOPO_JSON" <<'PY'
import json, sys
t = json.load(open(sys.argv[1]))
ready = [n for n in t.get("nodes", []) if n.get("state") == "ready" and n.get("resp_addr") and n.get("http_addr")]
sys.exit(0 if len(ready) == 3 and t.get("leader_id") == 1 else 1)
PY
    then P3_OK=1; break; fi
  fi
  sleep 0.04
done
P3_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $P3_T0))")"
[[ "$P3_OK" == "1" ]] || { echo "FAIL P3: 3-node topology did not converge" >&2; cat "$TOPO_JSON" >&2 || true; exit 1; }
[[ "$P3_MS" -lt 4000 ]] || { echo "FAIL P3: 3-node convergence too slow (${P3_MS}ms)" >&2; exit 1; }
"$BIN" kubectl --kubeconfig "$KC" describe node p3-agent-1 | grep -q "init-pro.io/rdb-node-id="
echo "OK   P3  RDB watch-driven 3-node topology converged in ${P3_MS}ms (Leader + 2 Agents ready, annotations verified)"

# --- P5: Follower non-DDL 200-KV burst + DML MVCC floor + live DDL + Keep-Alive 32-req batch ---
P5_DDL_MS="$(python3 - "$S_RESP" "$S_HRANA" "$A1_HRANA" "$S_HTTP" "$RDB_TOK" <<'PY'
import json, socket, sys, time, urllib.request

s_resp, s_hrana, a1_hrana, s_http, tok = sys.argv[1:6]

def resp_enc(args):
    parts = [f"*{len(args)}\r\n".encode()]
    for a in args:
        b = a.encode()
        parts.append(f"${len(b)}\r\n".encode() + b + b"\r\n")
    return b"".join(parts)

def hrana(port, stmts):
    body = json.dumps({"requests": [{"type": "execute", "stmt": {"sql": q}} for q in stmts]}).encode()
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v2/pipeline",
        data=body,
        method="POST",
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {tok}"},
    )
    with urllib.request.urlopen(req, timeout=5) as r:
        assert r.status == 200
        return json.loads(r.read().decode())

# 1) Create table t1 + row 1 on Leader and wait for Follower visibility
hrana(s_hrana, [
    "CREATE TABLE IF NOT EXISTS p5_t1 (id INTEGER PRIMARY KEY, val TEXT)",
    "INSERT INTO p5_t1 (id, val) VALUES (1, 'init')",
])
for _ in range(60):
    rows = hrana(a1_hrana, ["SELECT val FROM p5_t1 WHERE id = 1"])["results"][0].get("response", {}).get("result", {}).get("rows", [])
    if rows and rows[0][0].get("value") == "init":
        break
    time.sleep(0.03)
else:
    raise AssertionError("P5: initial row not visible on Follower")

# 2) Burst 200 non-DDL RESP keys on Leader via single connection + DML-only INSERT row 2
with socket.create_connection(("127.0.0.1", int(s_resp)), timeout=5) as sock:
    sock.sendall(resp_enc(["AUTH", tok]))
    assert sock.recv(1024).startswith(b"+OK")
    for i in range(200):
        sock.sendall(resp_enc(["SET", f"p5:burst:{i}", f"v{i}"]))
        assert sock.recv(1024).startswith(b"+OK")

hrana(s_hrana, ["INSERT INTO p5_t1 (id, val) VALUES (2, 'dml-after-burst')"])
for _ in range(60):
    rows = hrana(a1_hrana, ["SELECT val FROM p5_t1 WHERE id = 2"])["results"][0].get("response", {}).get("result", {}).get("rows", [])
    if rows and rows[0][0].get("value") == "dml-after-burst":
        break
    time.sleep(0.03)
else:
    raise AssertionError("P5: DML-only row 2 not visible on Follower (MVCC floor)")

# 3) Second DDL + measure propagation latency on Follower
t0 = time.monotonic()
hrana(s_hrana, [
    "CREATE TABLE IF NOT EXISTS p5_t2 (id INTEGER PRIMARY KEY, tag TEXT)",
    "INSERT INTO p5_t2 (id, tag) VALUES (9, 'ddl-ok')",
])
for _ in range(80):
    res = hrana(a1_hrana, ["SELECT tag FROM p5_t2 WHERE id = 9"])
    rows = res["results"][0].get("response", {}).get("result", {}).get("rows", [])
    if rows and rows[0][0].get("value") == "ddl-ok":
        break
    time.sleep(0.02)
else:
    raise AssertionError("P5: second DDL did not propagate to Follower")
ddl_ms = max(1, int((time.monotonic() - t0) * 1000))
assert ddl_ms < 2000, f"P5: DDL propagation too slow: {ddl_ms}ms"

# 4) Pipelined HTTP/1.1 Keep-Alive 32-request batch on single TCP socket to /healthz
with socket.create_connection(("127.0.0.1", int(s_http)), timeout=5) as sock:
    req_one = f"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{s_http}\r\nConnection: keep-alive\r\n\r\n".encode()
    sock.sendall(req_one * 32)
    buf = b""
    seen = 0
    while seen < 32:
        chunk = sock.recv(65536)
        assert chunk, f"Keep-Alive closed early after {seen}/32 responses"
        buf += chunk
        while b"\r\n\r\n" in buf:
            hdr, rest = buf.split(b"\r\n\r\n", 1)
            cl = 0
            for line in hdr.split(b"\r\n")[1:]:
                if line.lower().startswith(b"content-length:"):
                    cl = int(line.split(b":", 1)[1].strip())
            if len(rest) < cl:
                break
            assert hdr.startswith(b"HTTP/1.1 200"), f"bad keep-alive status: {hdr[:32]!r}"
            buf = rest[cl:]
            seen += 1
print(ddl_ms)
PY
)"
echo "OK   P5  Follower non-DDL 200-KV + DML MVCC floor + live DDL (${P5_DDL_MS}ms) + HTTP/1.1 Keep-Alive 32-req batch 200 OK"

# Shut down cleartext 3-node cluster cleanly before TLS P4 check
kill -TERM "$A2_PID" "$A1_PID" "$SRV_PID"
wait "$A2_PID" || true; wait "$A1_PID" || true; wait "$SRV_PID" || true
PIDS=()

# --- P4: k3as symlink multicall + TLS file/inline CA + describe (Secret redacted) + leading flags + delete -f - + admin 401/200 ---
"$K3AS_LINK" --version | grep -qi "init-pro"
TLS_KC="$TMP/tls-kc.yaml"
TLS_KC_INLINE="$TMP/tls-kc-inline.yaml"
TOK_CSV="$TMP/tokens.csv"
ADMIN_TOK="$(python3 -c 'import secrets; print(secrets.token_hex(12))')"
printf '%s,admin,uid-1,"system:masters"\n' "$ADMIN_TOK" > "$TOK_CSV"
chmod 600 "$TOK_CSV"

"$K3AS_LINK" server --data-dir "$TMP/tls-srv" --bind-address 127.0.0.1 --https-listen-port "$TLS_API" \
  --tls-san 127.0.0.1 --token-file "$TOK_CSV" --write-kubeconfig "$TLS_KC" \
  --disable-kube-proxy --disable-registry --disable-pipeline --disable-anyhome \
  --rdb-repl-bind "127.0.0.1:$TLS_REPL" --rdb-resp-bind "127.0.0.1:$TLS_RESP" \
  --rdb-http-bind "127.0.0.1:$TLS_HTTP" --rdb-extent-bind off \
  --rdb-token "$RDB_TOK" >"$TMP/tls-srv.log" 2>&1 &
TLS_PID=$!; PIDS+=("$TLS_PID")

for _ in $(seq 1 80); do
  [[ -f "$TLS_KC" ]] && "$K3AS_LINK" rdb health --addr "http://127.0.0.1:$TLS_HTTP" >/dev/null 2>&1 && break
  sleep 0.1
done

python3 - "$TLS_KC" "$TLS_KC_INLINE" <<'PY'
import base64, pathlib, re, sys
src = pathlib.Path(sys.argv[1]).read_text()
m = re.search(r"certificate-authority:\s*(\S+)", src)
assert m, "certificate-authority missing from generated kubeconfig"
b64 = base64.b64encode(pathlib.Path(m.group(1)).read_bytes()).decode("ascii")
pathlib.Path(sys.argv[2]).write_text(
    re.sub(r"certificate-authority:\s*\S+", f"certificate-authority-data: {b64}", src, count=1)
)
PY

# Verify BOTH file-CA and inline CA-data kubeconfigs with BOTH kubectl and rdb CLI
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC" get cm -n kube-system | grep -q "k3as-rdb-topology"
"$K3AS_LINK" rdb nodes --kubeconfig "$TLS_KC" -o json | grep -q '"leader_id": 1'
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" get cm -n kube-system | grep -q "k3as-rdb-topology"
"$K3AS_LINK" rdb nodes --kubeconfig "$TLS_KC_INLINE" -o json | grep -q '"leader_id": 1'

P4_MANIFEST="$TMP/p4.yaml"
cat > "$P4_MANIFEST" <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata:
  name: p4-web
  namespace: default
  labels: { app: p4 }
spec:
  replicas: 2
  selector:
    matchLabels: { app: p4 }
  template:
    metadata:
      labels: { app: p4 }
    spec:
      containers:
      - name: web
        image: nginx:1.25
---
apiVersion: v1
kind: Service
metadata:
  name: p4-svc
  namespace: default
spec:
  selector: { app: p4 }
  ports:
  - port: 80
    targetPort: 8080
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: p4-cfg
  namespace: default
  labels: { app: p4 }
data:
  mode: fast
---
apiVersion: v1
kind: Secret
metadata:
  name: p4-sec
  namespace: default
type: Opaque
data:
  apiKey: bmV2ZXItZWNoby1zZWNyZXQtcGF5bG9hZC05OTk=
YAML

"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" apply -f "$P4_MANIFEST" >/dev/null
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" -n default get cm -l app=p4 -o wide | grep -q "p4-cfg"
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" describe deploy p4-web -n default | grep -q "2 desired"
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" describe svc p4-svc -n default | grep -q "80"
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" describe cm p4-cfg -n default | grep -q "fast"
SEC_DESC="$("$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" describe secret p4-sec -n default)"
echo "$SEC_DESC" | grep -q "apiKey"
echo "$SEC_DESC" | grep -q "bytes"
if echo "$SEC_DESC" | grep -qE "never-echo-secret-payload-999|bmV2ZXItZWNoby1zZWNyZXQtcGF5bG9hZC05OTk="; then
  echo "FAIL P4: Secret value leaked in kubectl describe secret output!" >&2
  exit 1
fi
"$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" delete -f - < "$P4_MANIFEST" >/dev/null
! "$K3AS_LINK" kubectl --kubeconfig "$TLS_KC_INLINE" get cm -n default | grep -q "p4-cfg"
python3 "$PROBE" admin-auth "127.0.0.1:$TLS_HTTP" "$RDB_TOK"

kill -TERM "$TLS_PID"; wait "$TLS_PID" || true; PIDS=()
for log in "$TMP"/*.log; do
  if grep -qi "panicked at" "$log"; then
    echo "FAIL P4: panic detected in $log" >&2
    grep -i -C 5 "panicked at" "$log" >&2
    exit 1
  fi
done
echo "OK   P4  k3as multicall + TLS file/inline CA + describe (Secret redacted) + leading flags + delete -f - + admin 401/200"
echo "=== ALL PERF & CLI E2E CHECKS PASSED (P1..P5) ==="
